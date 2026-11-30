//! ⑨ 视频合并：FFmpeg concat demuxer + `-c copy`，不转码。
//!
//! 行为与 Python 版一致的地方：
//! - 按文件名自然排序；
//! - 按「硬参数签名」分组：编码/分辨率/像素格式/profile/帧率/像素比/旋转/音轨结构
//!   完全相同的文件进同一组，同参数文件即使被别的文件隔开也能拼到一起；
//! - 单文件组直接重新封装，多文件组走 concat 列表；
//! - 输出名 `<首个文件名>_合并<suffix>`，同名自动加序号。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::ffmpeg;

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
}

/// Python v2.12：超过这个时长的片段默认不参与合并。
pub const LONG_VIDEO_SEC: f64 = 300.0;

/// v2.12：严格大于 5 分钟才算超长，正好 5:00 的片段仍然参与合并。
fn exceeds_long_limit(duration: f64) -> bool {
    duration > LONG_VIDEO_SEC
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

#[derive(Debug, Clone)]
struct Item {
    path: PathBuf,
    signature: Signature,
    duration: f64,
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

fn suffix_for(items: &[Item]) -> &'static str {
    let codecs: Vec<&str> = items.iter().map(|item| item.signature.codec.as_str()).collect();
    let audio_ok = items.iter().all(|item| {
        item.signature
            .audio
            .iter()
            .all(|(codec, _)| matches!(codec.as_str(), "aac" | "mp3" | "ac3" | "eac3" | "alac" | "mp2"))
    });
    let extensions: Vec<String> = items
        .iter()
        .map(|item| {
            item.path
                .extension()
                .map(|value| value.to_string_lossy().to_lowercase())
                .unwrap_or_default()
        })
        .collect();
    let all = |list: &[&str]| codecs.iter().all(|codec| list.contains(codec));
    if codecs.iter().all(|codec| matches!(*codec, "h264" | "hevc" | "av1" | "mpeg4" | "vp9"))
        && audio_ok
        && extensions.iter().all(|ext| matches!(ext.as_str(), "mp4" | "m4v" | "mov"))
    {
        return ".mp4";
    }
    if all(&["vp8", "vp9", "av1"]) && extensions.iter().all(|ext| ext == "webm") {
        return ".webm";
    }
    if extensions.iter().all(|ext| matches!(ext.as_str(), "ts" | "m2ts" | "mts")) {
        return ".ts";
    }
    ".mkv"
}

fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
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
        if !candidate.exists() {
            return candidate;
        }
    }
    path.to_path_buf()
}

fn output_path(items: &[Item], out_dir: &Path) -> PathBuf {
    let stem = items[0]
        .path
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "merge".to_string());
    let stem: String = stem.chars().take(120).collect();
    unique_path(&out_dir.join(format!("{stem}_合并{}", suffix_for(items))))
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

fn merge_group(
    ffmpeg_path: &Path,
    items: &[Item],
    out_dir: &Path,
    log: &mut impl FnMut(String, u8),
) -> Result<PathBuf, String> {
    let dest = output_path(items, out_dir);
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-y".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    let list_path = out_dir.join(format!(".ft_concat_{}.txt", std::process::id()));
    if items.len() == 1 {
        args.extend(["-i".into(), items[0].path.to_string_lossy().to_string()]);
    } else {
        let paths: Vec<PathBuf> = items.iter().map(|item| item.path.clone()).collect();
        write_concat_list(&paths, &list_path)?;
        args.extend([
            "-f".into(),
            "concat".into(),
            "-safe".into(),
            "0".into(),
            "-i".into(),
            list_path.to_string_lossy().to_string(),
        ]);
    }
    args.extend(
        ["-map", "0", "-c", "copy", "-movflags", "+faststart", "-f"]
            .iter()
            .map(|item| item.to_string()),
    );
    args.push(
        match destination_format(dest.extension().and_then(|value| value.to_str()).unwrap_or("")) {
            "mp4" => "mp4",
            "webm" => "webm",
            "ts" => "mpegts",
            _ => "matroska",
        }
        .to_string(),
    );
    args.push(dest.to_string_lossy().to_string());
    let result = ffmpeg::run(ffmpeg_path, &args);
    let _ = fs::remove_file(&list_path);
    let (code, text) = result?;
    if code != 0 || !dest.is_file() {
        let _ = fs::remove_file(&dest);
        return Err(text.lines().last().unwrap_or("ffmpeg 返回非 0").to_string());
    }
    log(
        format!(
            "  ✔ 生成 {}（{} 个片段）",
            dest.file_name().unwrap_or_default().to_string_lossy(),
            items.len()
        ),
        0,
    );
    Ok(dest)
}

fn destination_format(ext: &str) -> &'static str {
    match ext {
        "mp4" | "m4v" | "mov" => "mp4",
        "webm" => "webm",
        "ts" => "mpegts",
        _ => "matroska",
    }
}

pub fn run(options: Options, log: &mut impl FnMut(String, u8)) -> Result<Summary, String> {
    let files = collect_videos(&options.source, options.recursive)?;
    if files.is_empty() {
        log("未找到视频文件。".into(), 0);
        return Ok(Summary::default());
    }
    let (ffmpeg_path, probe) =
        ffmpeg::locate().ok_or("未找到 ffmpeg。把 ffmpeg.exe 和 ffprobe.exe 放进程序目录。")?;
    let probe = probe.ok_or("未找到 ffprobe，无法读取视频参数。")?;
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

    let mut buckets: HashMap<Signature, Vec<Item>> = HashMap::new();
    let mut order: Vec<Signature> = Vec::new();
    let mut unreadable = 0usize;
    let mut skipped_long = 0usize;
    for path in files {
        match probe_item(&probe, &path) {
            Some(item) => {
                if options.skip_long && exceeds_long_limit(item.duration) {
                    skipped_long += 1;
                    log(
                        format!(
                            "  ↷ 超过 5 分钟已跳过：{}",
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ),
                        0,
                    );
                    continue;
                }
                let key = item.signature.clone();
                if !buckets.contains_key(&key) {
                    order.push(key.clone());
                }
                buckets.entry(key).or_default().push(item);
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
        if skipped_long > 0 {
            log(
                format!("{skipped_long} 个片段都超过 5 分钟，已按选项全部跳过。"),
                1,
            );
            return Ok(Summary {
                skipped_long,
                ..Summary::default()
            });
        }
        return Err("所有文件都无法读取视频参数。".into());
    }

    log(
        format!(
            "共 {} 个可读文件，分为 {} 组（参数完全一致的才同组）{}",
            buckets.values().map(|items| items.len()).sum::<usize>(),
            order.len(),
            if unreadable > 0 {
                format!("，{unreadable} 个无法读取")
            } else {
                String::new()
            }
        ),
        0,
    );

    let mut summary = Summary {
        groups: order.len(),
        skipped_long,
        ..Summary::default()
    };
    if skipped_long > 0 {
        log(
            format!("已按选项跳过 {skipped_long} 个超过 5 分钟的片段。"),
            0,
        );
    }
    let mut moved = Vec::new();
    for (index, key) in order.iter().enumerate() {
        let items = &buckets[key];
        let first = &items[0];
        log(
            format!(
                "组{}：{} 个片段 · {}×{} · {} · {}",
                index + 1,
                items.len(),
                first.signature.width,
                first.signature.height,
                first.signature.codec,
                first
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
            ),
            0,
        );
        for item in items.iter().skip(1) {
            log(
                format!(
                    "    + {}",
                    item.path.file_name().unwrap_or_default().to_string_lossy()
                ),
                0,
            );
        }
        if items.len() == 1 && !options.single_default {
            summary.skipped_single += 1;
            log("  ↷ 单文件组不单独输出（可在页面上勾选「单文件组也单独输出」）".into(), 0);
            continue;
        }
        if options.dry_run {
            continue;
        }
        match merge_group(&ffmpeg_path, items, &out_dir, log) {
            Ok(_) => {
                summary.merged += 1;
                if items.len() == 1 {
                    summary.singles += 1;
                }
                if options.move_sources {
                    moved.extend(items.iter().map(|item| item.path.clone()));
                }
            }
            Err(error) => {
                summary.failed += 1;
                log(format!("  ✘ 组{} 合并失败：{error}", index + 1), 2);
            }
        }
    }
    if options.move_sources && !moved.is_empty() {
        let archive = out_dir.join("已合并");
        if fs::create_dir_all(&archive).is_ok() {
            for path in moved {
                let name = path
                    .file_name()
                    .map(|value| value.to_string_lossy().to_string())
                    .unwrap_or_default();
                let target = unique_path(&archive.join(name));
                let _ = fs::rename(&path, &target);
            }
            log(format!("源文件已移到：{}", archive.display()), 0);
        }
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, codec: &str, ext: &str) -> Item {
        Item {
            path: PathBuf::from(format!("D:/x/{name}.{ext}")),
            signature: Signature {
                codec: codec.into(),
                width: 1920,
                height: 1080,
                pix_fmt: "yuv420p".into(),
                profile: "High".into(),
                frame_rate: "30/1".into(),
                sar: "1:1".into(),
                rotation: 0,
                audio: vec![("aac".into(), "2".into())],
            },
            duration: 10.0,
        }
    }

    #[test]
    fn picks_mp4_only_when_container_and_codecs_fit() {
        assert_eq!(suffix_for(&[item("a", "h264", "mp4")]), ".mp4");
        assert_eq!(suffix_for(&[item("a", "h264", "mkv")]), ".mkv");
        assert_eq!(suffix_for(&[item("a", "hevc", "mov")]), ".mp4");
        assert_eq!(suffix_for(&[item("a", "vp9", "webm")]), ".webm");
    }

    #[test]
    fn output_name_uses_first_stem_and_suffix() {
        let dir = std::env::temp_dir();
        let path = output_path(&[item("a", "h264", "mp4")], &dir);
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
