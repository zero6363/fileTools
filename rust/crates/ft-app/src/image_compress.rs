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
    /// 勾选“设置图片压缩”；不勾时按质量 100 处理。
    pub enable_compress: bool,
    /// 保留 Exif（当前仅对 JPEG 原样复制场景生效）。
    pub keep_exif: bool,
    /// 0 = mozjpeg，1 = 内置编码器
    pub encoder: i64,
    /// 压缩失败时复制原图到 faildir。
    pub collect_failed: bool,
    pub faildir: PathBuf,
    /// 勾选后把处理日志追加到 compressor.log。
    pub enable_log: bool,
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

#[derive(Debug, Clone)]
pub struct FileResult {
    pub path: PathBuf,
    /// 完成 / 跳过 / 动图 / 只读 / 失败
    pub status: &'static str,
    pub detail: String,
    /// 0=未处理 1=压缩成功 2=变大 3=通过 4=动图 5=只读 6=失败
    pub category: i32,
    pub before: u64,
    pub after: Option<u64>,
    pub quality: Option<u8>,
    /// 实际输出文件（覆盖原图且换格式时与 path 不同）。
    pub target: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct BatchResult {
    pub summary: Summary,
    pub files: Vec<FileResult>,
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

pub fn is_image_file(path: &Path) -> bool {
    IMAGE_EXTS.contains(&ext_lower(path).as_str())
}

fn is_jpeg_ext(ext: &str) -> bool {
    matches!(ext, "jpg" | "jpeg" | "jpe" | "jfif")
}

/// 取出 JPEG 里需要原样保留的 APP1 段（Exif / XMP）。
/// 用 cjpeg 或 image 重编码都会丢掉这些段，勾选“保留 Exif”时在写盘前塞回去。
fn jpeg_app1_segments(data: &[u8]) -> Vec<Vec<u8>> {
    let mut segments = Vec::new();
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return segments;
    }
    let mut offset = 2usize;
    while offset + 4 <= data.len() {
        if data[offset] != 0xFF {
            break;
        }
        let marker = data[offset + 1];
        if marker == 0xDA {
            break;
        }
        if matches!(marker, 0x00 | 0xD8 | 0xD9) {
            offset += 2;
            continue;
        }
        let length = u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
        if length < 2 || offset + 2 + length > data.len() {
            break;
        }
        let payload = &data[offset + 4..offset + 2 + length];
        let keep = marker == 0xE1
            && (payload.starts_with(b"Exif\0\0")
                || payload.starts_with(b"http://ns.adobe.com/xap/1.0/")
                || payload.starts_with(b"http://ns.adobe.com/xmp/extension/"));
        if keep {
            segments.push(data[offset..offset + 2 + length].to_vec());
        }
        offset += 2 + length;
    }
    segments
}

fn copy_jpeg_app1(source: &Path, target: &Path) -> Result<(), String> {
    let source_data = fs::read(source).map_err(|error| format!("读取 Exif 失败：{error}"))?;
    let segments = jpeg_app1_segments(&source_data);
    if segments.is_empty() {
        return Ok(());
    }
    let target_data = fs::read(target).map_err(|error| format!("读取目标图片失败：{error}"))?;
    if target_data.len() < 2 || target_data[0] != 0xFF || target_data[1] != 0xD8 {
        return Ok(());
    }
    if !jpeg_app1_segments(&target_data).is_empty() {
        return Ok(());
    }
    let mut output = Vec::with_capacity(target_data.len() + segments.iter().map(Vec::len).sum::<usize>());
    output.extend_from_slice(&target_data[..2]);
    for segment in &segments {
        output.extend_from_slice(segment);
    }
    output.extend_from_slice(&target_data[2..]);
    fs::write(target, output).map_err(|error| format!("写回 Exif 失败：{error}"))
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
pub fn is_animated(path: &Path) -> bool {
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
    if data.len() > 8
        && ((&data[0..4] == b"II*\0") || (&data[0..4] == b"MM\0*"))
    {
        return tiff_page_count(&data) > 1;
    }
    false
}

/// 粗略统计 TIFF 的 IFD 数量；多于 1 个就当作多页/动图。
fn tiff_page_count(data: &[u8]) -> usize {
    let little = &data[0..2] == b"II";
    let read_u16 = |offset: usize| -> Option<u16> {
        let bytes = data.get(offset..offset + 2)?;
        Some(if little {
            u16::from_le_bytes([bytes[0], bytes[1]])
        } else {
            u16::from_be_bytes([bytes[0], bytes[1]])
        })
    };
    let read_u32 = |offset: usize| -> Option<u32> {
        let bytes = data.get(offset..offset + 4)?;
        Some(if little {
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        } else {
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        })
    };
    let Some(mut offset) = read_u32(4).map(|value| value as usize) else {
        return 0;
    };
    let mut pages = 0usize;
    while offset > 0 && offset + 2 <= data.len() && pages < 64 {
        let Some(count) = read_u16(offset).map(usize::from) else {
            break;
        };
        pages += 1;
        let next_at = offset + 2 + count * 12;
        let Some(next) = read_u32(next_at).map(|value| value as usize) else {
            break;
        };
        if next == offset {
            break;
        }
        offset = next;
    }
    pages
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
    Ok { before: u64, after: u64, target: PathBuf },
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
    let target_quality = if options.enable_compress {
        options.quality
    } else {
        100
    };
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
                if quality <= target_quality {
                    return Ok(Outcome::Passed("源量化质量不高于目标质量"));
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
    let moz_tools = if options.encoder == 0 { tools } else { None };
    let keep_exif = options.keep_exif && source_is_jpeg && is_jpeg_target;
    let result = if is_jpeg_target {
        if let Some((cjpeg, jpegtran)) = moz_tools {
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
                target_quality.to_string(),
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
            encode_with_image(source, &temp, "jpg", target_quality)?;
        }
        true
    } else {
        encode_with_image(source, &temp, &out_ext, target_quality)?;
        true
    };
    if keep_exif {
        copy_jpeg_app1(source, &temp)?;
    }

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
    Ok(Outcome::Ok {
        before,
        after,
        target,
    })
}

pub fn collect_images(source: &Path, recursive: bool) -> Result<Vec<PathBuf>, String> {
    collect(source, recursive)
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
    run_files(&options, files, log)
}

/// 直接处理一份明确文件列表（来自 ⑬ 拖入列表）；不再扫描源目录。
pub fn run_files(
    options: &Options,
    files: Vec<PathBuf>,
    log: &mut impl FnMut(String, u8),
) -> Result<Summary, String> {
    Ok(run_files_report(options, files, log, &|_, _| {})?.summary)
}

fn failure_dir(source: &Path, options: &Options) -> PathBuf {
    if options.faildir.is_absolute() {
        return options.faildir.clone();
    }
    source
        .parent()
        .map(|parent| parent.join(&options.faildir))
        .unwrap_or_else(|| options.faildir.clone())
}

fn collect_failed_file(source: &Path, options: &Options, log: &mut impl FnMut(String, u8)) {
    if !options.collect_failed {
        return;
    }
    let dir = failure_dir(source, options);
    if let Err(error) = fs::create_dir_all(&dir) {
        log(format!("创建失败收集目录失败 {}：{error}", dir.display()), 2);
        return;
    }
    let dest = fsops::unique_path(&dir.join(source.file_name().unwrap_or_default()));
    match fs::copy(source, &dest) {
        Ok(_) => log(format!("已复制失败文件到 {}", dest.display()), 0),
        Err(error) => log(format!("复制失败文件失败 {}：{error}", source.display()), 2),
    }
}

fn append_compressor_log(message: &str) {
    let path = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("compressor.log")))
        .unwrap_or_else(|| PathBuf::from("compressor.log"));
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let _ = writeln!(file, "{timestamp} {message}");
    }
}

/// 直接处理一份明确文件列表（来自 ⑬ 拖入列表）；返回逐文件状态给界面。
pub fn run_files_report(
    options: &Options,
    files: Vec<PathBuf>,
    log: &mut impl FnMut(String, u8),
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<BatchResult, String> {
    if files.is_empty() {
        log("未找到支持的图片。".into(), 0);
        return Ok(BatchResult::default());
    }
    if options.save_mode == 2 && options.outdir.as_os_str().is_empty() {
        return Err("保存到指定目录时必须填写输出目录。".into());
    }
    if options.save_mode == 2 {
        fs::create_dir_all(&options.outdir)
            .map_err(|error| format!("创建输出目录失败：{error}"))?;
    }
    let tools = mozjpeg_tools();
    let mut log_line = |message: String, level: u8| {
        if options.enable_log {
            append_compressor_log(&message);
        }
        log(message, level);
    };
    if tools.is_none() && options.encoder == 0 {
        log_line(
            "提示：未找到 bin\\mozjpeg（cjpeg/jpegtran），本次使用内置 JPEG 编码回退。".into(),
            2,
        );
    }
    log_line(
        format!(
            "共 {} 张图片，质量 {}，{}，开始处理…",
            files.len(),
            if options.enable_compress {
                options.quality
            } else {
                100
            },
            if options.to_jpeg {
                "统一转为 JPG"
            } else {
                "保持原格式"
            }
        ),
        0,
    );
    let total = files.len();
    let target_quality = if options.enable_compress {
        options.quality
    } else {
        100
    };
    let mut result = BatchResult::default();
    for (index, path) in files.into_iter().enumerate() {
        let label = path.display().to_string();
        let before = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        let source_quality = estimate_jpeg_quality(&path);
        let mut target = None;
        let (status, detail, category, after, quality) = match compress_one(&path, options, tools.as_ref()) {
            Ok(Outcome::Ok { before, after, target: output }) => {
                if options.save_mode == 0 && output != path {
                    target = Some(output);
                }
                result.summary.ok += 1;
                result.summary.saved_bytes += before as i64 - after as i64;
                let ratio = if before > 0 {
                    (1.0 - after as f64 / before as f64) * 100.0
                } else {
                    0.0
                };
                let detail = format!(
                    "{} → {}（省 {ratio:.1}%）",
                    human_size(before),
                    human_size(after)
                );
                log_line(format!("✔ {label}　{detail}"), 0);
                ("完成", detail, 1, Some(after), Some(target_quality))
            }
            Ok(Outcome::Passed(reason)) => {
                let bigger = reason.contains("体积更大");
                if bigger {
                    result.summary.bigger += 1;
                } else {
                    result.summary.passed += 1;
                }
                log_line(format!("跳过·{reason}　{label}"), 0);
                (
                    "跳过",
                    reason.to_string(),
                    if bigger { 2 } else { 3 },
                    Some(before),
                    source_quality,
                )
            }
            Ok(Outcome::Animated) => {
                result.summary.animated += 1;
                log_line(format!("跳过·动图　{label}"), 0);
                ("动图", "动图，已跳过".into(), 4, Some(before), source_quality)
            }
            Ok(Outcome::Readonly) => {
                result.summary.readonly += 1;
                log_line(format!("跳过·只读　{label}"), 0);
                ("只读", "文件只读，已跳过".into(), 5, Some(before), source_quality)
            }
            Err(error) => {
                result.summary.failed += 1;
                log_line(format!("✘ {label}：{error}"), 2);
                collect_failed_file(&path, options, &mut log_line);
                ("失败", error, 6, None, source_quality)
            }
        };
        result.files.push(FileResult {
            path,
            status,
            detail,
            category,
            before,
            after,
            quality,
            target,
        });
        progress(index + 1, total);
    }
    Ok(result)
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
            enable_compress: true,
            keep_exif: false,
            encoder: 0,
            collect_failed: false,
            faildir: PathBuf::from("dist"),
            enable_log: false,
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
    fn overwrite_to_jpg_reports_the_new_target() {
        let dir = temp_dir("overwrite-jpg");
        let src = dir.join("a.png");
        let image = image::RgbImage::from_fn(64, 48, |x, y| {
            image::Rgb([(x * 4) as u8, (y * 5) as u8, ((x + y) * 3) as u8])
        });
        image.save(&src).unwrap();
        let original_len = fs::metadata(&src).unwrap().len();
        let options = Options {
            source: src.clone(),
            save_mode: 0,
            outdir: PathBuf::new(),
            to_jpeg: true,
            quality: 60,
            force: false,
            recursive: false,
            enable_compress: true,
            keep_exif: false,
            encoder: 1,
            collect_failed: false,
            faildir: PathBuf::from("dist"),
            enable_log: false,
        };
        let mut log = |_message: String, _kind: u8| {};
        let batch = run_files_report(&options, vec![src.clone()], &mut log, &|_done: usize, _total: usize| {}).unwrap();
        let result = &batch.files[0];
        let target = result.target.as_ref().unwrap();
        assert_eq!(target, &dir.join("a.jpg"));
        assert!(target.is_file());
        assert!(!src.exists(), "覆盖原图并换格式时应删除旧 png");
        assert_eq!(result.before, original_len);
        assert!(result.after.unwrap() < result.before);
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

    #[test]
    fn skips_when_source_quality_equals_target() {
        let dir = temp_dir("equal-quality");
        let path = dir.join("q75.jpg");
        write_jpeg(&path, 75);
        let quality = estimate_jpeg_quality(&path).unwrap();
        let options = Options {
            source: path.clone(),
            save_mode: 0,
            outdir: PathBuf::new(),
            to_jpeg: true,
            quality,
            force: false,
            recursive: false,
            enable_compress: true,
            keep_exif: false,
            encoder: 1,
            collect_failed: false,
            faildir: PathBuf::from("dist"),
            enable_log: false,
        };
        let before = fs::read(&path).unwrap();
        let mut log = |_message: String, _kind: u8| {};
        let batch = run_files_report(&options, vec![path.clone()], &mut log, &|_done: usize, _total: usize| {}).unwrap();
        assert_eq!(batch.summary.passed, 1);
        assert_eq!(batch.summary.ok, 0);
        assert_eq!(batch.files[0].status, "跳过");
        assert_eq!(fs::read(&path).unwrap(), before, "跳过后不应改写源文件");
        let _ = fs::remove_dir_all(dir);
    }
}
