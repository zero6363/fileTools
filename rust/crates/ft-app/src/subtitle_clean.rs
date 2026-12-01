//! ⑭ 视频字幕清理：按文件主名配对，把「没有视频的字幕」移进 `novideo/`，
//! 反向把「没有字幕的视频」移进 `nosrt/`。
//!
//! 与 Python `run_orphan_scan` 一致：不要求同目录；`abc.zh.srt` 这类语言后缀
//! 最多剥 3 层后再匹配；两个归档目录本身不参与扫描。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::fsops;

#[derive(Debug, Clone)]
pub struct Options {
    pub video_exts: String,
    pub sub_exts: String,
    pub recursive: bool,
    pub lang_suffix: bool,
    /// true = 反向模式：处理没有字幕的视频
    pub reverse: bool,
    /// true = 只列出，不移动
    pub preview: bool,
}

#[derive(Debug, Default)]
pub struct Summary {
    pub videos: usize,
    pub subtitles: usize,
    pub orphan_subs: usize,
    pub moved_subs: usize,
    pub nosrt_videos: usize,
    pub moved_videos: usize,
}

fn normalize_exts(text: &str, default: &[&str]) -> Vec<String> {
    let normalized = text.replace(['，', '、', '；', ',', ';'], " ");
    let mut result: Vec<String> = normalized
        .split_whitespace()
        .map(|item| {
            item.trim_start_matches('*')
                .trim_start_matches('.')
                .to_ascii_lowercase()
        })
        .filter(|item| !item.is_empty())
        .collect();
    if result.is_empty() {
        result = default.iter().map(|item| item.to_string()).collect();
    }
    result
}

fn split_stem(name: &str) -> (String, String) {
    match name.rfind('.') {
        Some(0) | None => (name.to_string(), String::new()),
        Some(pos) => (
            name[..pos].to_string(),
            name[pos + 1..].to_ascii_lowercase(),
        ),
    }
}

fn lang_variants(stem: &str, limit: usize) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = stem.to_string();
    for _ in 0..limit {
        let Some(pos) = current.rfind('.') else {
            break;
        };
        current.truncate(pos);
        if current.is_empty() {
            break;
        }
        result.push(current.to_lowercase());
    }
    result
}

fn is_archive_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("novideo") || name.eq_ignore_ascii_case("nosrt")
        })
}

/// 扫描视频和字幕；递归时跳过所有 novideo/nosrt 归档目录。
fn scan_media(
    root: &Path,
    options: &Options,
    video_exts: &HashSet<String>,
    sub_exts: &HashSet<String>,
) -> Result<(Vec<(PathBuf, String)>, Vec<(PathBuf, String)>), String> {
    let mut videos = Vec::new();
    let mut subs = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|error| format!("无法读取目录 {}：{error}", dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                if options.recursive && !is_archive_dir(&path) {
                    stack.push(path);
                }
                continue;
            }
            let Some(name) = path.file_name().map(|value| value.to_string_lossy().to_string())
            else {
                continue;
            };
            let (stem, ext) = split_stem(&name);
            if video_exts.contains(&ext) {
                videos.push((path, stem));
            } else if sub_exts.contains(&ext) {
                subs.push((path, stem));
            }
        }
    }
    Ok((videos, subs))
}

/// 归档目录跟着文件走：`sub/a.srt` -> `sub/novideo/a.srt`。
fn archive_dir_for(path: &Path, folder: &str) -> PathBuf {
    path.parent()
        .map(|parent| parent.join(folder))
        .unwrap_or_else(|| PathBuf::from(folder))
}

fn relative_label(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

pub fn run(
    root: &Path,
    options: &Options,
    log: &mut impl FnMut(String),
) -> Result<Summary, String> {
    if !root.is_dir() {
        return Err(format!("目录不存在：{}", root.display()));
    }
    let video_exts: HashSet<String> = normalize_exts(
        &options.video_exts,
        &["mp4", "mkv", "mov", "avi", "ts", "flv", "wmv", "webm", "m4v"],
    )
    .into_iter()
    .collect();
    let sub_exts: HashSet<String> =
        normalize_exts(&options.sub_exts, &["srt", "ass", "ssa", "sub"])
            .into_iter()
            .collect();

    let (videos, subs) = scan_media(root, options, &video_exts, &sub_exts)?;
    log(format!(
        "扫描完成：视频 {} 个，字幕 {} 个。",
        videos.len(),
        subs.len()
    ));

    let mut summary = Summary {
        videos: videos.len(),
        subtitles: subs.len(),
        ..Summary::default()
    };

    if options.reverse {
        let mut sub_stems: HashSet<String> = HashSet::new();
        for (_, stem) in &subs {
            sub_stems.insert(stem.to_lowercase());
            if options.lang_suffix {
                for variant in lang_variants(stem, 3) {
                    sub_stems.insert(variant);
                }
            }
        }
        let orphans: Vec<&(PathBuf, String)> = videos
            .iter()
            .filter(|(_, stem)| !sub_stems.contains(&stem.to_lowercase()))
            .collect();
        summary.nosrt_videos = orphans.len();
        log(format!("反向模式：无字幕视频 {} 个（字幕一律不动）。", orphans.len()));
        if orphans.is_empty() {
            log("没有发现无字幕伴生的视频。".into());
        } else if options.preview {
            for (path, _) in &orphans {
                log(format!("  [仅列出] {}", relative_label(root, path)));
            }
        } else {
            for (path, _) in &orphans {
                let dest_dir = archive_dir_for(path, "nosrt");
                if let Err(error) = fs::create_dir_all(&dest_dir) {
                    log(format!(
                        "  无法创建 {}：{error}",
                        dest_dir.display()
                    ));
                    continue;
                }
                let dest = fsops::unique_path(&dest_dir.join(path.file_name().unwrap_or_default()));
                match fs::rename(path, &dest).or_else(|_| {
                    fs::copy(path, &dest).and_then(|_| fs::remove_file(path))
                }) {
                    Ok(()) => {
                        summary.moved_videos += 1;
                        log(format!(
                            "  已移动：{} -> {}",
                            relative_label(root, path),
                            relative_label(root, &dest)
                        ));
                    }
                    Err(error) => log(format!(
                        "  移动失败：{} -> {error}",
                        relative_label(root, path)
                    )),
                }
            }
        }
    } else {
        let video_stems: HashSet<String> = videos
            .iter()
            .map(|(_, stem)| stem.to_lowercase())
            .collect();
        let mut orphans: Vec<(PathBuf, String)> = Vec::new();
        for (path, stem) in &subs {
            let direct = video_stems.contains(&stem.to_lowercase());
            let via_lang = options.lang_suffix
                && lang_variants(stem, 3)
                    .iter()
                    .any(|variant| video_stems.contains(variant));
            if direct || via_lang {
                continue;
            }
            orphans.push((path.clone(), stem.clone()));
        }
        summary.orphan_subs = orphans.len();
        log(format!(
            "默认模式：无视频字幕 {} 个（视频不动）。",
            orphans.len()
        ));
        if orphans.is_empty() {
            log("没有发现无视频伴生的字幕。".into());
        } else if options.preview {
            for (path, _) in &orphans {
                log(format!("  [仅列出] {}", relative_label(root, path)));
            }
        } else {
            for (path, _) in orphans {
                let dest_dir = archive_dir_for(&path, "novideo");
                if let Err(error) = fs::create_dir_all(&dest_dir) {
                    log(format!("  无法创建 {}：{error}", dest_dir.display()));
                    continue;
                }
                let dest =
                    fsops::unique_path(&dest_dir.join(path.file_name().unwrap_or_default()));
                match fs::rename(&path, &dest).or_else(|_| {
                    fs::copy(&path, &dest).and_then(|_| fs::remove_file(&path))
                }) {
                    Ok(()) => {
                        summary.moved_subs += 1;
                        log(format!(
                            "  已移动：{} -> {}",
                            relative_label(root, &path),
                            relative_label(root, &dest)
                        ));
                    }
                    Err(error) => log(format!(
                        "  移动失败：{} -> {error}",
                        relative_label(root, &path)
                    )),
                }
            }
        }
    }

    if options.preview {
        log("预览结束：未移动任何文件。".into());
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ft-subtitle-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn moves_only_orphan_subtitles_and_keeps_language_suffix() {
        let dir = temp_dir("default");
        fs::write(dir.join("a.mp4"), b"v").unwrap();
        fs::write(dir.join("a.srt"), b"s").unwrap();
        fs::write(dir.join("b.mkv"), b"v").unwrap();
        fs::write(dir.join("b.zh.srt"), b"s").unwrap();
        fs::write(dir.join("orphan.ass"), b"s").unwrap();
        let options = Options {
            video_exts: String::new(),
            sub_exts: String::new(),
            recursive: false,
            lang_suffix: true,
            reverse: false,
            preview: false,
        };
        let summary = run(&dir, &options, &mut |_| {}).unwrap();
        assert_eq!(summary.orphan_subs, 1);
        assert_eq!(summary.moved_subs, 1);
        assert!(dir.join("novideo").join("orphan.ass").is_file());
        assert!(dir.join("a.srt").is_file());
        assert!(dir.join("b.zh.srt").is_file());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn reverse_mode_moves_videos_without_subtitles() {
        let dir = temp_dir("reverse");
        fs::write(dir.join("a.mp4"), b"v").unwrap();
        fs::write(dir.join("a.srt"), b"s").unwrap();
        fs::write(dir.join("c.mp4"), b"v").unwrap();
        let options = Options {
            video_exts: String::new(),
            sub_exts: String::new(),
            recursive: false,
            lang_suffix: true,
            reverse: true,
            preview: false,
        };
        let summary = run(&dir, &options, &mut |_| {}).unwrap();
        assert_eq!(summary.nosrt_videos, 1);
        assert!(dir.join("nosrt").join("c.mp4").is_file());
        assert!(dir.join("a.mp4").is_file());
        let _ = fs::remove_dir_all(dir);
    }
}
