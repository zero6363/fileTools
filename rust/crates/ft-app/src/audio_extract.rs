//! ⑪ 音轨提取：`ffmpeg -c:a copy` 原样抽出第一条音轨，不转码。
//!
//! 与 Python 版一致的关键点：
//! - 已存在同名音频（任意音频扩展名）→ 跳过，判定放在 ffprobe 之前；
//! - 按音轨编码选容器：aac/alac → m4a、mp3、flac、opus → opus、vorbis → ogg，其余 mka；
//! - 先写 `~ae_<hex>.part` 再改名，绝不直写正式名；
//! - 临时文件必须显式 `-f <muxer>`（`.part` 推不出格式）。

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
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub ok: usize,
    pub skip: usize,
    pub noaudio: usize,
    pub fail: usize,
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
fn scan(root: &Path, exts: &HashSet<String>, recursive: bool) -> Vec<(PathBuf, PathBuf)> {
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
                    stack.push((path, rel.join(entry.file_name())));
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
}

impl NameCache {
    fn new() -> Self {
        Self {
            data: HashMap::new(),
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

    fn add(&mut self, folder: &Path, name: &str) {
        self.data
            .entry(folder.to_path_buf())
            .or_default()
            .insert(name.to_lowercase());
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

    if cache.has_any(folder, &base) {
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
                cache.add(folder, &format!("{base}{ext}"));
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
                if fsops::path_exists(&dest) {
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
    let files = scan(&options.source, &exts, options.recursive);
    if files.is_empty() {
        log("未找到匹配的视频文件。".into(), 0);
        return Ok(Summary::default());
    }
    log(format!("共找到 {} 个视频文件，开始提取音轨…", files.len()), 0);
    fs::create_dir_all(&options.dest)
        .map_err(|error| format!("创建输出目录失败：{error}"))?;

    let summary = Arc::new(Mutex::new(Summary::default()));
    let log = Arc::new(Mutex::new(log));
    let next = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicUsize::new(0));
    let total = files.len();
    let threads = options.threads.clamp(1, 16).min(files.len().max(1));
    let files = Arc::new(files);

    std::thread::scope(|scope| {
        for _ in 0..threads {
            let files = Arc::clone(&files);
            let summary = Arc::clone(&summary);
            let log = Arc::clone(&log);
            let next = Arc::clone(&next);
            let done = Arc::clone(&done);
            let options = options.clone();
            let ffmpeg_path = ffmpeg_path.clone();
            let probe = probe.clone();
            scope.spawn(move || {
                let mut cache = NameCache::new();
                let mut swept = HashSet::new();
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some((src, rel)) = files.get(index) else {
                        break;
                    };
                    let folder = if options.per_video_dir {
                        src.parent()
                            .map(Path::to_path_buf)
                            .unwrap_or_else(|| options.dest.clone())
                    } else if options.keep_structure && !rel.as_os_str().is_empty() {
                        options.dest.join(rel)
                    } else {
                        options.dest.clone()
                    };
                    let (result, kind) = extract_one(
                        &ffmpeg_path,
                        probe.as_deref(),
                        src,
                        &folder,
                        &options.container,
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
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let args: Vec<String> = [
            "-hide_banner", "-y", "-loglevel", "error",
            "-f", "lavfi", "-i", "testsrc=size=160x120:rate=15",
            "-f", "lavfi", "-i", "sine=frequency=440",
            "-t", "0.6", "-c:v", "mpeg4", "-c:a", "aac", "-shortest",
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
                dest: out.clone(),
                exts: "mp4".into(),
                container: "auto".into(),
                recursive: false,
                keep_structure: true,
                per_video_dir: false,
                threads: 2,
            },
            &mut |message, _| lines.push(message),
            &|_, _| {},
        )
        .unwrap();
        assert_eq!(summary.ok, 1, "lines: {lines:?}");
        assert!(out.join("clip.m4a").is_file());
        let _ = fs::remove_dir_all(dir);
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
