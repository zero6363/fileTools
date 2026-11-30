//! ⑬ 图片压缩：优先 mozjpeg（cjpeg 重编码 / jpegtran 无损回退），
//! 目标不是 JPEG 时用 image crate 按原格式重编码。
//!
//! 与 Python 版一致的红线：
//! - 压缩后体积 >= 原图 → 不替换，保留原图；
//! - 只读文件原地覆盖 → 跳过；
//! - 动图 → 跳过（重编码会丢帧）；
//! - 保存模式：0 覆盖 / 1 `_压缩` / 2 输出目录；同名目标自动加 `_2/_3`。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::ffmpeg;
use crate::fsops;

const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp", "tif", "tiff"];

const STD_LUMA: [u32; 64] = [
    16, 11, 12, 14, 12, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40,
    57, 69, 56, 14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64,
    81, 104, 113, 92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112,
];

#[derive(Clone, Debug)]
pub struct Options {
    pub source: PathBuf,
    /// 保存模式：0 覆盖 / 1 加 `_压缩` / 2 输出到 outdir
    pub save_mode: i64,
    pub outdir: PathBuf,
    /// true = 统一转 JPG；false = 保持原格式
    pub to_jpeg: bool,
    pub quality: u8,
    /// 源质量低于目标质量时也强行重编码
    pub force: bool,
    pub recursive: bool,
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub ok: usize,
    pub bigger: usize,
    pub passed: usize,
    pub animated: usize,
    pub readonly: usize,
    pub failed: usize,
    pub saved_bytes: i64,
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn is_jpeg_ext(ext: &str) -> bool {
    matches!(ext, "jpg" | "jpeg" | "jpe" | "jfif")
}

fn ijg_table(quality: u32) -> [u32; 64] {
    let scale = if quality < 50 {
        5000 / quality
    } else {
        200 - 2 * quality
    };
    let mut table = [0u32; 64];
    for (index, value) in STD_LUMA.iter().enumerate() {
        table[index] = ((value * scale + 50) / 100).clamp(1, 255);
    }
    table
}

/// 解析 JPEG 的 DQT 亮度表并反推质量（1–100）；失败返回 None。
pub fn estimate_jpeg_quality(path: &Path) -> Option<u8> {
    let data = fs::read(path).ok()?;
    let head = &data[..data.len().min(65536)];
    if head.len() < 4 || head[0] != 0xFF || head[1] != 0xD8 {
        return None;
    }
    let mut index = 2usize;
    let mut table: Option<Vec<u32>> = None;
    while index + 4 < head.len() {
        if head[index] != 0xFF {
            index += 1;
            continue;
        }
        let marker = head[index + 1];
        index += 2;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if marker == 0xDB {
            let segment = ((head[index] as usize) << 8) | head[index + 1] as usize;
            let mut cursor = index + 2;
            let end = (index + segment).min(head.len());
            while cursor < end {
                let info = head[cursor];
                let precision = (info >> 4) & 0x0F;
                cursor += 1;
                let count = if precision == 1 { 128 } else { 64 };
                let step = if precision == 1 { 2 } else { 1 };
                let mut values = Vec::new();
                let mut offset = 0;
                while offset < count {
                    if cursor + step > head.len() {
                        break;
                    }
                    let value = if precision == 1 {
                        ((head[cursor] as u32) << 8) | head[cursor + 1] as u32
                    } else {
                        head[cursor] as u32
                    };
                    values.push(value);
                    cursor += step;
                    offset += step;
                }
                if values.len() == 64 && table.is_none() {
                    table = Some(values);
                }
            }
            index = end;
        } else if index + 1 < head.len() {
            let segment = ((head[index] as usize) << 8) | head[index + 1] as usize;
            if segment < 2 {
                break;
            }
            index += segment;
        } else {
            break;
        }
    }
    let table = table?;
    let mut best_quality = 1u8;
    let mut best_distance = u64::MAX;
    for quality in 1..=100u32 {
        let reference = ijg_table(quality);
        let distance: u64 = reference
            .iter()
            .zip(table.iter())
            .map(|(a, b)| {
                let diff = *a as i64 - *b as i64;
                (diff * diff) as u64
            })
            .sum();
        if distance < best_distance {
            best_distance = distance;
            best_quality = quality as u8;
            if distance == 0 {
                break;
            }
        }
    }
    Some(best_quality)
}

fn is_readonly(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.permissions().readonly())
        .unwrap_or(false)
}

/// 动图检测：GIF 多个图像描述符，或 WebP 含 ANIM 块。
fn is_animated(path: &Path) -> bool {
    let Ok(data) = fs::read(path) else {
        return false;
    };
    if data.len() > 3 && &data[0..3] == b"GIF" {
        let mut count = 0;
        let mut index = 13usize;
        while index + 1 < data.len() {
            if data[index] == 0x2C {
                count += 1;
                if count > 1 {
                    return true;
                }
            } else if data[index] == 0x3B {
                break;
            }
            index += 1;
        }
        return false;
    }
    if data.len() > 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return data.windows(4).any(|window| window == b"ANIM");
    }
    false
}

fn avoid_collision(target: &Path, source: &Path) -> PathBuf {
    if target == source || !fsops::path_exists(&target) {
        return target.to_path_buf();
    }
    let parent = target.parent().unwrap_or(Path::new("."));
    let stem = target
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = target
        .extension()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    for index in 2..10_000 {
        let name = if ext.is_empty() {
            format!("{stem}_{index}")
        } else {
            format!("{stem}_{index}.{ext}")
        };
        let candidate = parent.join(name);
        if !fsops::path_exists(&candidate) {
            return candidate;
        }
    }
    target.to_path_buf()
}

fn target_path(source: &Path, options: &Options) -> (PathBuf, String) {
    let src_ext = ext_lower(source);
    let mut ext = if options.to_jpeg && !is_jpeg_ext(&src_ext) {
        "jpg".to_string()
    } else {
        src_ext.clone()
    };
    if ext.is_empty() {
        ext = "jpg".to_string();
    }
    let stem = source
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let candidate = match options.save_mode {
        1 => source.with_file_name(format!("{stem}_压缩.{ext}")),
        2 => options.outdir.join(format!("{stem}.{ext}")),
        _ => source.with_file_name(format!("{stem}.{ext}")),
    };
    (avoid_collision(&candidate, source), ext)
}

fn mozjpeg_tools() -> Option<(PathBuf, PathBuf)> {
    for root in ffmpeg::app_roots() {
        let dir = root.join("bin").join("mozjpeg");
        let cjpeg = dir.join("cjpeg.exe");
        let jpegtran = dir.join("jpegtran.exe");
        if cjpeg.is_file() && jpegtran.is_file() {
            return Some((cjpeg, jpegtran));
        }
    }
    None
}

/// 把任意可解码图片写成 PPM(P6)，给 cjpeg 当输入。
fn write_ppm(source: &Path, dest: &Path) -> Result<(), String> {
    let image = image::ImageReader::open(source)
        .map_err(|error| format!("打开失败：{error}"))?
        .with_guessed_format()
        .map_err(|error| format!("识别格式失败：{error}"))?
        .decode()
        .map_err(|error| format!("解码失败：{error}"))?
        .to_rgb8();
    let mut file = fs::File::create(dest).map_err(|error| format!("写入 PPM 失败：{error}"))?;
    write!(file, "P6\n{} {}\n255\n", image.width(), image.height())
        .map_err(|error| format!("写入 PPM 失败：{error}"))?;
    file.write_all(image.as_raw())
        .map_err(|error| format!("写入 PPM 失败：{error}"))
}

fn encode_with_image(source: &Path, dest: &Path, ext: &str, quality: u8) -> Result<(), String> {
    let image = image::ImageReader::open(source)
        .map_err(|error| format!("打开失败：{error}"))?
        .with_guessed_format()
        .map_err(|error| format!("识别格式失败：{error}"))?
        .decode()
        .map_err(|error| format!("解码失败：{error}"))?;
    match ext {
        "jpg" | "jpeg" => {
            let mut output =
                fs::File::create(dest).map_err(|error| format!("创建文件失败：{error}"))?;
            let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, quality);
            image
                .to_rgb8()
                .write_with_encoder(encoder)
                .map_err(|error| format!("JPEG 编码失败：{error}"))
        }
        "png" => image
            .save_with_format(dest, image::ImageFormat::Png)
            .map_err(|error| format!("PNG 编码失败：{error}")),
        "webp" => image
            .save_with_format(dest, image::ImageFormat::WebP)
            .map_err(|error| format!("WebP 编码失败：{error}")),
        "bmp" => image
            .save_with_format(dest, image::ImageFormat::Bmp)
            .map_err(|error| format!("BMP 编码失败：{error}")),
        "tif" | "tiff" => image
            .save_with_format(dest, image::ImageFormat::Tiff)
            .map_err(|error| format!("TIFF 编码失败：{error}")),
        other => Err(format!("不支持的输出格式：{other}")),
    }
}

enum Outcome {
    Ok { before: u64, after: u64 },
    Passed(&'static str),
    Animated,
    Readonly,
}

fn compress_one(
    source: &Path,
    options: &Options,
    tools: Option<&(PathBuf, PathBuf)>,
) -> Result<Outcome, String> {
    let src_ext = ext_lower(source);
    let (target, out_ext) = target_path(source, options);
    if options.save_mode == 0 && target == source && is_readonly(source) {
        return Ok(Outcome::Readonly);
    }
    if is_animated(source) {
        return Ok(Outcome::Animated);
    }
    let before = fs::metadata(source)
        .map_err(|error| format!("读取文件大小失败：{error}"))?
        .len();
    let source_is_jpeg = is_jpeg_ext(&src_ext);
    let existing_quality = if source_is_jpeg {
        estimate_jpeg_quality(source)
    } else {
        None
    };
    if out_ext == "jpg" || out_ext == "jpeg" {
        if !options.force {
            if let Some(quality) = existing_quality {
                if quality < options.quality {
                    return Ok(Outcome::Passed("源量化质量低于目标质量"));
                }
            }
        }
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("创建目录失败：{error}"))?;
    }
    let temp = target.with_extension(format!(
        "{}.tmp",
        target
            .extension()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default()
    ));
    let _ = fs::remove_file(&temp);

    let is_jpeg_target = out_ext == "jpg" || out_ext == "jpeg";
    let result = if is_jpeg_target {
        if let Some((cjpeg, jpegtran)) = tools {
            let ppm = if source_is_jpeg {
                None
            } else {
                let ppm = temp.with_extension("ppm");
                write_ppm(source, &ppm)?;
                Some(ppm)
            };
            let input = ppm.as_deref().unwrap_or(source);
            let args: Vec<String> = vec![
                "-quality".into(),
                options.quality.to_string(),
                "-optimize".into(),
                "-progressive".into(),
                "-outfile".into(),
                temp.to_string_lossy().to_string(),
                input.to_string_lossy().to_string(),
            ];
            let first = ffmpeg::run(cjpeg, &args);
            let ok = matches!(&first, Ok((0, _)));
            if !ok && source_is_jpeg {
                let args: Vec<String> = vec![
                    "-optimize".into(),
                    "-copy".into(),
                    "all".into(),
                    "-outfile".into(),
                    temp.to_string_lossy().to_string(),
                    source.to_string_lossy().to_string(),
                ];
                let (code, text) = ffmpeg::run(jpegtran, &args)?;
                if code != 0 {
                    let _ = fs::remove_file(&temp);
                    return Err(format!("jpegtran 失败：{text}"));
                }
            } else if let Err(error) = first {
                let _ = fs::remove_file(&temp);
                return Err(error);
            } else if !ok {
                let (_, text) = first.unwrap();
                let _ = fs::remove_file(&temp);
                return Err(format!("cjpeg 失败：{text}"));
            }
            if let Some(ppm) = ppm {
                let _ = fs::remove_file(ppm);
            }
        } else {
            encode_with_image(source, &temp, "jpg", options.quality)?;
        }
        true
    } else {
        encode_with_image(source, &temp, &out_ext, options.quality)?;
        true
    };

    let after = fs::metadata(&temp)
        .map(|meta| meta.len())
        .map_err(|error| format!("读取临时文件失败：{error}"))?;
    if !result || after >= before {
        let _ = fs::remove_file(&temp);
        return Ok(Outcome::Passed(if after == before {
            "压缩后体积未变小"
        } else {
            "压缩后体积更大"
        }));
    }
    if target != source && fsops::path_exists(&target) {
        let _ = fs::remove_file(&target);
    }
    fs::rename(&temp, &target).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("替换目标文件失败：{error}")
    })?;
    // 统一 JPG 且覆盖原图：旧扩展名文件（如 .png）删除
    if options.save_mode == 0 && target != source && fsops::path_exists(&source) {
        let _ = fs::remove_file(source);
    }
    Ok(Outcome::Ok { before, after })
}

fn collect(source: &Path, recursive: bool) -> Result<Vec<PathBuf>, String> {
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
        let mut subdirs = Vec::new();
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
                    subdirs.push(path);
                }
            } else if IMAGE_EXTS.contains(&ext_lower(&path).as_str()) {
                result.push(path);
            }
        }
        subdirs.sort();
        subdirs.reverse();
        stack.extend(subdirs);
    }
    result.sort_by(|a, b| crate::fsops::natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    Ok(result)
}

pub fn run(options: Options, log: &mut impl FnMut(String, u8)) -> Result<Summary, String> {
    let files = collect(&options.source, options.recursive)?;
    if files.is_empty() {
        log("未找到支持的图片。".into(), 0);
        return Ok(Summary::default());
    }
    if options.save_mode == 2 && options.outdir.as_os_str().is_empty() {
        return Err("保存到指定目录时必须填写输出目录。".into());
    }
    if options.save_mode == 2 {
        fs::create_dir_all(&options.outdir)
            .map_err(|error| format!("创建输出目录失败：{error}"))?;
    }
    let tools = mozjpeg_tools();
    if tools.is_none() {
        log(
            "提示：未找到 bin\\mozjpeg（cjpeg/jpegtran），本次使用内置 JPEG 编码回退。".into(),
            2,
        );
    }
    log(
        format!(
            "共找到 {} 张图片，质量 {}，{}，开始处理…",
            files.len(),
            options.quality,
            if options.to_jpeg {
                "统一转为 JPG"
            } else {
                "保持原格式"
            }
        ),
        0,
    );
    let mut summary = Summary::default();
    for path in files {
        let label = path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        match compress_one(&path, &options, tools.as_ref()) {
            Ok(Outcome::Ok { before, after }) => {
                summary.ok += 1;
                summary.saved_bytes += before as i64 - after as i64;
                let ratio = if before > 0 {
                    (1.0 - after as f64 / before as f64) * 100.0
                } else {
                    0.0
                };
                log(
                    format!(
                        "✔ {label}　{} → {}（省 {ratio:.1}%）",
                        human_size(before),
                        human_size(after)
                    ),
                    0,
                );
            }
            Ok(Outcome::Passed(reason)) => {
                if reason.contains("体积更大") {
                    summary.bigger += 1;
                } else {
                    summary.passed += 1;
                }
                log(format!("跳过·{reason}　{label}"), 0);
            }
            Ok(Outcome::Animated) => {
                summary.animated += 1;
                log(format!("跳过·动图　{label}"), 0);
            }
            Ok(Outcome::Readonly) => {
                summary.readonly += 1;
                log(format!("跳过·只读　{label}"), 0);
            }
            Err(error) => {
                summary.failed += 1;
                log(format!("✘ {label}：{error}"), 2);
            }
        }
    }
    Ok(summary)
}

fn human_size(bytes: u64) -> String {
    let value = bytes as f64;
    if value < 1024.0 {
        format!("{bytes} B")
    } else if value < 1024.0 * 1024.0 {
        format!("{:.1} KB", value / 1024.0)
    } else if value < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} MB", value / 1_048_576.0)
    } else {
        format!("{:.2} GB", value / 1_073_741_824.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ft-compress-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_jpeg(path: &Path, quality: u8) {
        let image = image::RgbImage::from_fn(64, 48, |x, y| {
            image::Rgb([(x * 4) as u8, (y * 5) as u8, ((x + y) * 3) as u8])
        });
        let mut file = fs::File::create(path).unwrap();
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut file, quality);
        image.write_with_encoder(encoder).unwrap();
    }

    #[test]
    fn estimates_quality_close_to_encoder() {
        let dir = temp_dir("quality");
        let path = dir.join("q75.jpg");
        write_jpeg(&path, 75);
        let quality = estimate_jpeg_quality(&path).unwrap();
        assert!((60..=90).contains(&quality), "quality={quality}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn target_naming_matches_python_modes() {
        let dir = temp_dir("naming");
        let src = dir.join("a.png");
        fs::write(&src, b"x").unwrap();
        let base = Options {
            source: src.clone(),
            save_mode: 0,
            outdir: PathBuf::new(),
            to_jpeg: true,
            quality: 80,
            force: false,
            recursive: false,
        };
        let (target, ext) = target_path(&src, &base);
        assert_eq!(ext, "jpg");
        assert_eq!(target, dir.join("a.jpg"));

        let mode1 = Options {
            save_mode: 1,
            ..base.clone()
        };
        let (target, _) = target_path(&src, &mode1);
        assert_eq!(target, dir.join("a_压缩.jpg"));

        let mode2 = Options {
            save_mode: 2,
            outdir: dir.join("out"),
            ..base.clone()
        };
        let (target, _) = target_path(&src, &mode2);
        assert_eq!(target, dir.join("out").join("a.jpg"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn detects_static_gif_as_not_animated() {
        let dir = temp_dir("gif");
        let path = dir.join("a.gif");
        fs::write(&path, b"GIF89a\x01\x00\x01\x00\x00\x00\x00;").unwrap();
        assert!(!is_animated(&path));
        let _ = fs::remove_dir_all(dir);
    }
}
