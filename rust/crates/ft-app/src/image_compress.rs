//! ⑬ 图片压缩：优先 mozjpeg（JPEG 走 jpegtran 无损重压缩，其它格式先转 PPM 再 cjpeg 重编码），
//! 两个工具都从 stdin 读、stdout 写，避免中文/特殊字符路径被 ANSI 代码页截断；
//! 目标不是 JPEG 时用 image crate 按原格式重编码。
//!
//! 与 Python 版一致的红线：
//! - 压缩后体积 >= 原图 → 不替换，保留原图；
//! - 只读文件原地覆盖 → 跳过；
//! - 动图 → 跳过（重编码会丢帧）；
//! - 保存模式：0 覆盖 / 1 `_压缩` / 2 输出目录；同名目标自动加 `_2/_3`。

use std::fs;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Instant;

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

fn read_prefix(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let file = fs::File::open(path).map_err(|error| format!("打开失败：{error}"))?;
    let mut data = Vec::with_capacity(limit.min(1_048_576) as usize);
    file.take(limit)
        .read_to_end(&mut data)
        .map_err(|error| format!("读取失败：{error}"))?;
    Ok(data)
}

fn insert_jpeg_app1(source: &Path, data: &mut Vec<u8>) -> Result<(), String> {
    // EXIF/XMP 都在 SOS 之前，通常只有几十 KB；SMB 上没必要把整张 17MB JPEG 再读一遍。
    let source_data = read_prefix(source, 1_048_576)
        .map_err(|error| format!("读取 Exif 失败：{error}"))?;
    let segments = jpeg_app1_segments(&source_data);
    if segments.is_empty() {
        return Ok(());
    }
    if data.len() < 2 || data[0] != 0xFF || data[1] != 0xD8 {
        return Ok(());
    }
    if !jpeg_app1_segments(data).is_empty() {
        return Ok(());
    }
    let mut output = Vec::with_capacity(data.len() + segments.iter().map(Vec::len).sum::<usize>());
    output.extend_from_slice(&data[..2]);
    for segment in &segments {
        output.extend_from_slice(segment);
    }
    output.extend_from_slice(&data[2..]);
    *data = output;
    Ok(())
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
/// 只读文件头 64 KiB：调色板 / DQT 段都在 SOF 之前，没必要把整张图读进内存。
pub fn estimate_jpeg_quality(path: &Path) -> Option<u8> {
    let file = fs::File::open(path).ok()?;
    let mut head = Vec::with_capacity(65536);
    file.take(65536).read_to_end(&mut head).ok()?;
    let head = head.as_slice();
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

/// 动图检测：GIF 多个图像描述符，或 WebP 含 ANIM 块。
pub fn is_animated(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    // PNG/JPEG 等常见格式只看文件头，不为了判断动图把整张 17MB 图片读一遍。
    let mut header = [0u8; 16];
    let Ok(read) = file.read(&mut header) else {
        return false;
    };
    let header = &header[..read];
    let is_gif = header.len() >= 3 && &header[0..3] == b"GIF";
    let is_webp = header.len() >= 12
        && &header[0..4] == b"RIFF"
        && &header[8..12] == b"WEBP";
    let is_tiff = header.len() >= 4
        && ((&header[0..4] == b"II*\0") || (&header[0..4] == b"MM\0*"));
    if !is_gif && !is_webp && !is_tiff {
        return false;
    }
    let mut data = Vec::new();
    if file.seek(SeekFrom::Start(0)).is_err() || file.read_to_end(&mut data).is_err() {
        return false;
    }
    if is_gif {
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
    if is_webp {
        return data.windows(4).any(|window| window == b"ANIM");
    }
    tiff_page_count(&data) > 1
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

fn target_path_base(source: &Path, options: &Options) -> (PathBuf, String) {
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
    (candidate, ext)
}

fn target_path(source: &Path, options: &Options) -> (PathBuf, String) {
    let (candidate, ext) = target_path_base(source, options);
    (avoid_collision(&candidate, source), ext)
}

/// 并发前先把目标路径分配好，避免不同目录的同名图片同时选中同一个输出文件。
///
/// 网络盘（SMB 映射盘 / UNC）上每次 `path_exists` 都是一次往返；旧实现每张图
/// 至少查一次，上千张图会在真正开始压缩前卡很久。这里改为每个输出目录只
/// `read_dir` 一次，后续同名判断全部在内存集合里完成。
fn plan_targets(files: &[PathBuf], options: &Options) -> Vec<(PathBuf, String)> {
    let mut reserved = std::collections::HashSet::<String>::new();
    let mut dir_names = std::collections::HashMap::<PathBuf, std::collections::HashSet<String>>::new();
    let mut plans = Vec::with_capacity(files.len());
    for source in files {
        let (candidate, out_ext) = target_path_base(source, options);
        if candidate == *source {
            reserved.insert(candidate.to_string_lossy().to_lowercase());
            plans.push((candidate, out_ext));
            continue;
        }
        let parent = candidate.parent().unwrap_or(Path::new(".")).to_path_buf();
        let names = dir_names.entry(parent.clone()).or_insert_with(|| {
            let mut set = std::collections::HashSet::new();
            if let Ok(entries) = fs::read_dir(&parent) {
                for entry in entries.flatten() {
                    set.insert(entry.file_name().to_string_lossy().to_lowercase());
                }
            }
            set
        });
        let stem = candidate
            .file_stem()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        let ext = candidate
            .extension()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| out_ext.clone());
        let mut picked = None;
        for index in 0..10_000 {
            let current = if index == 0 {
                candidate.clone()
            } else {
                parent.join(format!("{stem}_{}.{ext}", index + 1))
            };
            let name = current
                .file_name()
                .map(|value| value.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let key = current.to_string_lossy().to_lowercase();
            if names.contains(&name) || reserved.contains(&key) {
                continue;
            }
            picked = Some((current, key, name));
            break;
        }
        if let Some((target, key, name)) = picked {
            names.insert(name);
            reserved.insert(key);
            plans.push((target, out_ext));
        } else {
            plans.push((candidate, out_ext));
        }
    }
    plans
}

pub fn mozjpeg_available() -> bool {
    mozjpeg_tools().is_some()
}

fn mozjpeg_tools() -> Option<(PathBuf, PathBuf)> {
    // 除了 exe 同目录，也查它的上级目录：debug 版经常放在 output，
    // 而开发机的 bin\mozjpeg 在项目根目录，避免因此退回极慢的内置编码器。
    let mut roots: Vec<PathBuf> = Vec::new();
    for root in ffmpeg::app_roots() {
        if !roots.contains(&root) {
            roots.push(root.clone());
        }
        if let Some(parent) = root.parent() {
            let parent = parent.to_path_buf();
            if !roots.contains(&parent) {
                roots.push(parent);
            }
        }
    }
    for root in roots {
        let dir = root.join("bin").join("mozjpeg");
        let cjpeg = dir.join("cjpeg.exe");
        let jpegtran = dir.join("jpegtran.exe");
        if cjpeg.is_file() && jpegtran.is_file() {
            return Some((cjpeg, jpegtran));
        }
    }
    None
}

static OUTPUT_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 输出临时文件必须留在目标目录（同卷 rename 才能原子替换），但文件名带
/// 进程号和序号，避免像固定 `xxx.tmp` 那样每次先 `remove_file` 探测一次——
/// 在 SMB 上这次“删除不存在的旧临时文件”也是一次网络往返。
struct OutputTemp(PathBuf);

impl OutputTemp {
    fn new(target: &Path) -> Self {
        let ext = target
            .extension()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        let seq = OUTPUT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!("{ext}.{:08x}-{seq}.tmp", std::process::id());
        Self(target.with_extension(name))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for OutputTemp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// 把任意可解码图片写成 PPM(P6) 内存块，直接通过 stdin 交给 cjpeg。
/// 这样 PNG/WebP 转 JPG 不再需要在本机临时目录写 ~72MB/张的 PPM 文件。
fn ppm_bytes(source: &Path) -> Result<Vec<u8>, String> {
    let image = image::ImageReader::open(source)
        .map_err(|error| format!("打开失败：{error}"))?
        .with_guessed_format()
        .map_err(|error| format!("识别格式失败：{error}"))?
        .decode()
        .map_err(|error| format!("解码失败：{error}"))?
        .to_rgb8();
    let header = format!("P6\n{} {}\n255\n", image.width(), image.height());
    let mut data = Vec::with_capacity(header.len() + image.as_raw().len());
    data.extend_from_slice(header.as_bytes());
    data.extend_from_slice(image.as_raw());
    Ok(data)
}

fn encode_with_image_bytes(source: &Path, ext: &str, quality: u8) -> Result<Vec<u8>, String> {
    let image = image::ImageReader::open(source)
        .map_err(|error| format!("打开失败：{error}"))?
        .with_guessed_format()
        .map_err(|error| format!("识别格式失败：{error}"))?
        .decode()
        .map_err(|error| format!("解码失败：{error}"))?;
    let mut buffer = Vec::new();
    match ext {
        "jpg" | "jpeg" => {
            let mut output = Cursor::new(&mut buffer);
            let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, quality);
            image
                .to_rgb8()
                .write_with_encoder(encoder)
                .map_err(|error| format!("JPEG 编码失败：{error}"))?;
        }
        "png" => image
            .write_to(&mut Cursor::new(&mut buffer), image::ImageFormat::Png)
            .map_err(|error| format!("PNG 编码失败：{error}"))?,
        "webp" => image
            .write_to(&mut Cursor::new(&mut buffer), image::ImageFormat::WebP)
            .map_err(|error| format!("WebP 编码失败：{error}"))?,
        "bmp" => image
            .write_to(&mut Cursor::new(&mut buffer), image::ImageFormat::Bmp)
            .map_err(|error| format!("BMP 编码失败：{error}"))?,
        "tif" | "tiff" => image
            .write_to(&mut Cursor::new(&mut buffer), image::ImageFormat::Tiff)
            .map_err(|error| format!("TIFF 编码失败：{error}"))?,
        other => return Err(format!("不支持的输出格式：{other}")),
    }
    Ok(buffer)
}

enum Outcome {
    Ok { before: u64, after: u64, target: PathBuf },
    Passed(&'static str),
    Animated,
    Readonly,
}

/// SMB / 杀软可能短暂占用刚写完的临时文件，Windows 重命名会报共享冲突；
/// 重试几次，避免单张图片因瞬时占用被判失败。
fn rename_with_retry(from: &Path, to: &Path, options: &Options, seq: usize) -> std::io::Result<()> {
    let mut last = None;
    for attempt in 0..6 {
        match fs::rename(from, to) {
            Ok(()) => {
                if attempt > 0 {
                    trace(
                        options,
                        format!("[file {seq}] stage=rename success after retry={attempt}"),
                    );
                }
                return Ok(());
            }
            Err(error) => {
                trace(
                    options,
                    format!(
                        "[file {seq}] stage=rename attempt={} failed error={error}",
                        attempt + 1
                    ),
                );
                last = Some(error);
                if attempt < 5 {
                    std::thread::sleep(std::time::Duration::from_millis(100 * (attempt + 1)));
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "rename failed")))
}

fn compress_one(
    seq: usize,
    source: &Path,
    options: &Options,
    tools: Option<&(PathBuf, PathBuf)>,
    target: PathBuf,
    out_ext: String,
    before: u64,
    readonly: bool,
) -> Result<Outcome, String> {
    let src_ext = ext_lower(source);
    let target_quality = if options.enable_compress {
        options.quality
    } else {
        100
    };
    trace(
        options,
        format!("[file {seq}] stage=check readonly/animated start"),
    );
    if options.save_mode == 0 && target == source && readonly {
        trace(options, format!("[file {seq}] stage=check result=readonly"));
        return Ok(Outcome::Readonly);
    }
    let animated_started = Instant::now();
    let animated = is_animated(source);
    trace(
        options,
        format!(
            "[file {seq}] stage=animated result={animated} elapsed={:.1}ms",
            animated_started.elapsed().as_secs_f64() * 1000.0
        ),
    );
    if animated {
        return Ok(Outcome::Animated);
    }
    let source_is_jpeg = is_jpeg_ext(&src_ext);
    trace(
        options,
        format!("[file {seq}] stage=quality start source_is_jpeg={source_is_jpeg}"),
    );
    let existing_quality = if source_is_jpeg {
        estimate_jpeg_quality(source)
    } else {
        None
    };
    trace(
        options,
        format!(
            "[file {seq}] stage=quality source_is_jpeg={} existing_quality={existing_quality:?}",
            source_is_jpeg
        ),
    );
    if out_ext == "jpg" || out_ext == "jpeg" {
        if !options.force {
            if let Some(quality) = existing_quality {
                if quality <= target_quality {
                    trace(
                        options,
                        format!(
                            "[file {seq}] stage=quality skip reason=source_quality<=target quality={quality} target={target_quality}"
                        ),
                    );
                    return Ok(Outcome::Passed("源量化质量不高于目标质量"));
                }
            }
        }
    }
    // 输出目录已在批次开始前统一创建；这里不再逐张对网络盘做 create_dir_all。
    let is_jpeg_target = out_ext == "jpg" || out_ext == "jpeg";
    let moz_tools = if options.encoder == 0 { tools } else { None };
    let keep_exif = options.keep_exif && source_is_jpeg && is_jpeg_target;

    // 先编码到内存：这样 EXIF 注入不需要把已写好的临时文件整张读出来再写回去。
    // 最终只有一种情况落盘两次：覆盖原图需要同卷临时文件 + rename 原子替换；
    // 另存/加_压缩目标本来就是新文件，直接写目标一次，不再产生输出临时文件。
    let mut encoded = if is_jpeg_target {
        if let Some((cjpeg, jpegtran)) = moz_tools {
            trace(
                options,
                format!(
                    "[file {seq}] stage=encode encoder=mozjpeg source_is_jpeg={source_is_jpeg} quality={target_quality}"
                ),
            );
            if source_is_jpeg {
                // JPEG 走 jpegtran 无损重压缩。mozjpeg 是控制台程序，按系统 ANSI 代码页
                // 解析命令行：文件名里含 U+00A0、生僻符号等字符时会被替换成 '?'，
                // 表现为“can't open ... for reading”。统一从 stdin 喂字节、stdout 收结果，
                // 彻底绕开路径编码，中文/特殊字符路径都能处理。
                let source_bytes =
                    fs::read(source).map_err(|error| format!("读取源文件失败：{error}"))?;
                let args: Vec<String> = vec!["-optimize".into(), "-copy".into(), "all".into()];
                let jpegtran_started = Instant::now();
                trace(
                    options,
                    format!(
                        "[file {seq}] stage=jpegtran start input=stdin bytes={}",
                        source_bytes.len()
                    ),
                );
                let (code, bytes, text) =
                    ffmpeg::run_bytes_with_input(jpegtran, &args, source_bytes)?;
                trace(
                    options,
                    format!(
                        "[file {seq}] stage=jpegtran done code={code} bytes={} elapsed={:.1}ms text={text}",
                        bytes.len(),
                        jpegtran_started.elapsed().as_secs_f64() * 1000.0
                    ),
                );
                if code != 0 || bytes.is_empty() {
                    return Err(format!("jpegtran 失败：{text}"));
                }
                bytes
            } else {
                let ppm_started = Instant::now();
                trace(
                    options,
                    format!(
                        "[file {seq}] stage=ppm start source={} dest=stdin",
                        source.display()
                    ),
                );
                let ppm = ppm_bytes(source)?;
                trace(
                    options,
                    format!(
                        "[file {seq}] stage=ppm done bytes={} elapsed={:.1}ms",
                        ppm.len(),
                        ppm_started.elapsed().as_secs_f64() * 1000.0
                    ),
                );
                let args: Vec<String> = vec![
                    "-quality".into(),
                    target_quality.to_string(),
                    "-optimize".into(),
                    "-progressive".into(),
                ];
                let cjpeg_started = Instant::now();
                trace(
                    options,
                    format!("[file {seq}] stage=cjpeg start input=stdin(PPM) output=memory"),
                );
                let (code, bytes, text) = ffmpeg::run_bytes_with_input(cjpeg, &args, ppm)?;
                trace(
                    options,
                    format!(
                        "[file {seq}] stage=cjpeg done code={code} bytes={} elapsed={:.1}ms text={text}",
                        bytes.len(),
                        cjpeg_started.elapsed().as_secs_f64() * 1000.0
                    ),
                );
                if code != 0 || bytes.is_empty() {
                    return Err(format!("cjpeg 失败：{text}"));
                }
                bytes
            }
        } else {
            trace(
                options,
                format!("[file {seq}] stage=encode encoder=builtin ext=jpg quality={target_quality}"),
            );
            let encode_started = Instant::now();
            let bytes = encode_with_image_bytes(source, "jpg", target_quality)?;
            trace(
                options,
                format!(
                    "[file {seq}] stage=encode done encoder=builtin bytes={} elapsed={:.1}ms",
                    bytes.len(),
                    encode_started.elapsed().as_secs_f64() * 1000.0
                ),
            );
            bytes
        }
    } else {
        trace(
            options,
            format!(
                "[file {seq}] stage=encode encoder=builtin ext={out_ext} quality={target_quality}"
            ),
        );
        let encode_started = Instant::now();
        let bytes = encode_with_image_bytes(source, &out_ext, target_quality)?;
        trace(
            options,
            format!(
                "[file {seq}] stage=encode done encoder=builtin bytes={} elapsed={:.1}ms",
                bytes.len(),
                encode_started.elapsed().as_secs_f64() * 1000.0
            ),
        );
        bytes
    };

    if keep_exif {
        let exif_started = Instant::now();
        trace(options, format!("[file {seq}] stage=exif start"));
        insert_jpeg_app1(source, &mut encoded)?;
        trace(
            options,
            format!(
                "[file {seq}] stage=exif done bytes={} elapsed={:.1}ms",
                encoded.len(),
                exif_started.elapsed().as_secs_f64() * 1000.0
            ),
        );
    }

    let after = encoded.len() as u64;
    trace(
        options,
        format!("[file {seq}] stage=compare after={after} before={before}"),
    );
    if after >= before {
        trace(
            options,
            format!(
                "[file {seq}] stage=compare keep_source after={after} before={before}"
            ),
        );
        return Ok(Outcome::Passed(if after == before {
            "压缩后体积未变小"
        } else {
            "压缩后体积更大"
        }));
    }

    let write_started = Instant::now();
    if target == source {
        // 覆盖原图：必须同卷临时文件 + rename，保证失败时原图还在。
        let temp = OutputTemp::new(&target);
        trace(
            options,
            format!(
                "[file {seq}] stage=write mode=atomic target={} temp={} bytes={after}",
                target.display(),
                temp.path().display()
            ),
        );
        fs::write(temp.path(), &encoded)
            .map_err(|error| format!("写入临时文件失败：{error}"))?;
        trace(
            options,
            format!(
                "[file {seq}] stage=write mode=atomic done elapsed={:.1}ms",
                write_started.elapsed().as_secs_f64() * 1000.0
            ),
        );
        let rename_started = Instant::now();
        trace(
            options,
            format!(
                "[file {seq}] stage=rename start target={} temp={}",
                target.display(),
                temp.path().display()
            ),
        );
        rename_with_retry(temp.path(), &target, options, seq)
            .map_err(|error| format!("替换目标文件失败：{error}"))?;
        trace(
            options,
            format!(
                "[file {seq}] stage=rename done elapsed={:.1}ms",
                rename_started.elapsed().as_secs_f64() * 1000.0
            ),
        );
    } else {
        // 另存/加_压缩：目标是新文件，直接写目标一次；失败时删掉半成品，源文件不动。
        trace(
            options,
            format!(
                "[file {seq}] stage=write mode=direct target={} bytes={after}",
                target.display()
            ),
        );
        // create_new 避免和目标目录里刚出现的同名文件互相覆盖；
        // 只有确认 create_new 成功后才允许在写失败时删除半成品。
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
        {
            Ok(file) => file,
            Err(error) => return Err(format!("创建目标文件失败：{error}")),
        };
        if let Err(error) = file.write_all(&encoded).and_then(|_| file.flush()) {
            drop(file);
            let _ = fs::remove_file(&target);
            return Err(format!("写入目标文件失败：{error}"));
        }
        trace(
            options,
            format!(
                "[file {seq}] stage=write mode=direct done elapsed={:.1}ms",
                write_started.elapsed().as_secs_f64() * 1000.0
            ),
        );
    }
    // 统一 JPG 且覆盖原图：旧扩展名文件（如 .png）删除
    if options.save_mode == 0 && target != source {
        let delete_started = Instant::now();
        let deleted = fs::remove_file(&source);
        trace(
            options,
            format!(
                "[file {seq}] stage=delete_source result={deleted:?} elapsed={:.1}ms",
                delete_started.elapsed().as_secs_f64() * 1000.0
            ),
        );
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
            // Windows 的 DirEntry 已带 FindFirstFile 返回的文件属性；
            // `symlink_metadata` 会为每个条目再打一次网络往返，SMB 上非常慢。
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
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

fn compressor_log_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("compressor.log")))
        .unwrap_or_else(|| PathBuf::from("compressor.log"))
}

static COMPRESSOR_LOG: OnceLock<Mutex<Option<fs::File>>> = OnceLock::new();

fn compressor_log_handle() -> &'static Mutex<Option<fs::File>> {
    COMPRESSOR_LOG.get_or_init(|| {
        let path = compressor_log_path();
        // 详细日志会累积；单文件超过 8MB 时轮转为 compressor.log.1，
        // 避免一次排查把用户的磁盘写满，也保留上一轮现场。
        if let Ok(meta) = fs::metadata(&path) {
            if meta.len() > 8 * 1024 * 1024 {
                let rotated = path.with_extension("log.1");
                let _ = fs::remove_file(&rotated);
                let _ = fs::rename(&path, &rotated);
            }
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        Mutex::new(file)
    })
}

fn append_compressor_log(message: &str) {
    let mut guard = compressor_log_handle()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(file) = guard.as_mut() {
        let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        // 每行立即 flush：排查卡死时，最后一行就是当前阶段，进程被杀也不丢。
        let _ = writeln!(file, "{timestamp} {message}");
        let _ = file.flush();
    }
}

/// 供 main 的导入流程写同一条详细日志；调用方自行判断是否开启日志。
pub fn diag_log(message: impl AsRef<str>) {
    append_compressor_log(message.as_ref());
}

pub fn compressor_log_file() -> PathBuf {
    compressor_log_path()
}

fn trace(options: &Options, message: impl AsRef<str>) {
    if options.enable_log {
        append_compressor_log(&format!(
            "[T{:?}] {}",
            std::thread::current().id(),
            message.as_ref()
        ));
    }
}

fn save_mode_label(mode: i64) -> &'static str {
    match mode {
        0 => "覆盖原图",
        1 => "原路径重命名（加_压缩）",
        2 => "保存到指定目录",
        _ => "未知",
    }
}

fn path_kind(path: &Path) -> &'static str {
    let text = path.to_string_lossy();
    if text.starts_with(r"\\") {
        "UNC/网络路径"
    } else if text.as_bytes().get(1) == Some(&b':') {
        "盘符路径"
    } else {
        "相对路径"
    }
}

fn log_batch_header(options: &Options, total: usize, workers: usize, tools: Option<&(PathBuf, PathBuf)>, target_quality: u8) {
    if !options.enable_log {
        return;
    }
    let exe = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "unknown".into());
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "unknown".into());
    let encoder = if options.encoder == 0 {
        if let Some((cjpeg, jpegtran)) = tools {
            format!("mozjpeg cjpeg={} jpegtran={}", cjpeg.display(), jpegtran.display())
        } else {
            "内置编码器（未找到 bin/mozjpeg）".to_string()
        }
    } else {
        "内置编码器".to_string()
    };
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    append_compressor_log("================================================================================");
    append_compressor_log(&format!(
        "[batch] start {stamp} pid={} os={} arch={}",
        std::process::id(),
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    append_compressor_log(&format!("[batch] exe={exe}"));
    append_compressor_log(&format!("[batch] cwd={cwd}"));
    append_compressor_log(&format!(
        "[batch] files={total} workers={workers} save_mode={} outdir={} ({}) target_quality={target_quality}",
        save_mode_label(options.save_mode),
        options.outdir.display(),
        path_kind(&options.outdir)
    ));
    append_compressor_log(&format!(
        "[batch] encoder={encoder} to_jpeg={} keep_exif={} force={} enable_compress={}",
        options.to_jpeg,
        options.keep_exif,
        options.force,
        options.enable_compress
    ));
    append_compressor_log(&format!(
        "[batch] ppm=stdin log={} fail_collect={} faildir={}",
        compressor_log_path().display(),
        options.collect_failed,
        options.faildir.display()
    ));
}

/// 直接处理一份明确文件列表（来自 ⑬ 拖入列表）；返回逐文件状态给界面。
pub fn run_files_report(
    options: &Options,
    files: Vec<PathBuf>,
    log: &mut impl FnMut(String, u8),
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<BatchResult, String> {
    run_files_report_observed(options, files, log, progress, &|_| {})
}

/// 与 `run_files_report` 相同，但每处理完一张图就回调一次，便于界面逐行更新状态。
pub fn run_files_report_observed(
    options: &Options,
    files: Vec<PathBuf>,
    log: &mut impl FnMut(String, u8),
    progress: &(dyn Fn(usize, usize) + Sync),
    file_done: &(dyn Fn(&FileResult) + Sync),
) -> Result<BatchResult, String> {
    run_files_report_inner(options, files, 1, log, progress, &|_| {}, file_done)
}

/// 多线程版本：`workers` 为实际并发数；日志、进度和逐文件回调仍由协调线程串行触发。
pub fn run_files_report_concurrent(
    options: &Options,
    files: Vec<PathBuf>,
    workers: usize,
    log: &mut impl FnMut(String, u8),
    progress: &(dyn Fn(usize, usize) + Sync),
    file_started: &(dyn Fn(&Path) + Sync),
    file_done: &(dyn Fn(&FileResult) + Sync),
) -> Result<BatchResult, String> {
    run_files_report_inner(
        options,
        files,
        workers,
        log,
        progress,
        file_started,
        file_done,
    )
}

fn process_one(
    seq: usize,
    path: PathBuf,
    options: &Options,
    tools: Option<&(PathBuf, PathBuf)>,
    plan: (PathBuf, String),
    target_quality: u8,
) -> (FileResult, String, u8) {
    let label = path.display().to_string();
    let file_started = Instant::now();
    trace(
        options,
        format!(
            "[file {seq}] start source={} ({}) target={} ext={}",
            path.display(),
            path_kind(&path),
            plan.0.display(),
            plan.1
        ),
    );
    let metadata_started = Instant::now();
    let metadata = fs::metadata(&path);
    let before = metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
    let readonly = metadata
        .as_ref()
        .map(|meta| meta.permissions().readonly())
        .unwrap_or(false);
    trace(
        options,
        match &metadata {
            Ok(meta) => format!(
                "[file {seq}] metadata ok bytes={} readonly={} elapsed={:.1}ms",
                meta.len(),
                meta.permissions().readonly(),
                metadata_started.elapsed().as_secs_f64() * 1000.0
            ),
            Err(error) => format!(
                "[file {seq}] metadata FAILED error={error} elapsed={:.1}ms",
                metadata_started.elapsed().as_secs_f64() * 1000.0
            ),
        },
    );
    let quality_started = Instant::now();
    let source_quality = estimate_jpeg_quality(&path);
    trace(
        options,
        format!(
            "[file {seq}] source_quality={:?} elapsed={:.1}ms",
            source_quality,
            quality_started.elapsed().as_secs_f64() * 1000.0
        ),
    );
    let mut target = None;
    let (status, detail, category, after, quality, message, level) =
        match compress_one(
            seq,
            &path,
            options,
            tools,
            plan.0,
            plan.1,
            before,
            readonly,
        ) {
            Ok(Outcome::Ok { after, target: output, .. }) => {
                if options.save_mode == 0 && output != path {
                    target = Some(output);
                }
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
                (
                    "完成",
                    detail.clone(),
                    1,
                    Some(after),
                    Some(target_quality),
                    format!("✔ {label}　{detail}"),
                    0,
                )
            }
            Ok(Outcome::Passed(reason)) => {
                let bigger = reason.contains("体积更大");
                (
                    "跳过",
                    reason.to_string(),
                    if bigger { 2 } else { 3 },
                    Some(before),
                    source_quality,
                    format!("跳过·{reason}　{label}"),
                    0,
                )
            }
            Ok(Outcome::Animated) => (
                "动图",
                "动图，已跳过".into(),
                4,
                Some(before),
                source_quality,
                format!("跳过·动图　{label}"),
                0,
            ),
            Ok(Outcome::Readonly) => (
                "只读",
                "文件只读，已跳过".into(),
                5,
                Some(before),
                source_quality,
                format!("跳过·只读　{label}"),
                0,
            ),
            Err(error) => (
                "失败",
                error.clone(),
                6,
                None,
                source_quality,
                format!("✘ {label}：{error}"),
                2,
            ),
        };
    trace(
        options,
        format!(
            "[file {seq}] done status={status} category={category} before={before} after={:?} elapsed={:.1}ms detail={detail}",
            after,
            file_started.elapsed().as_secs_f64() * 1000.0
        ),
    );
    (
        FileResult {
            path,
            status,
            detail,
            category,
            before,
            after,
            quality,
            target,
        },
        message,
        level,
    )
}

fn record_summary(summary: &mut Summary, item: &FileResult) {
    match item.category {
        1 => {
            summary.ok += 1;
            summary.saved_bytes +=
                item.before as i64 - item.after.unwrap_or(item.before) as i64;
        }
        2 => summary.bigger += 1,
        3 => summary.passed += 1,
        4 => summary.animated += 1,
        5 => summary.readonly += 1,
        6 => summary.failed += 1,
        _ => {}
    }
}

enum WorkMessage {
    Started(usize),
    Finished(FileResult, String, u8),
}

fn run_files_report_inner(
    options: &Options,
    files: Vec<PathBuf>,
    workers: usize,
    log: &mut impl FnMut(String, u8),
    progress: &(dyn Fn(usize, usize) + Sync),
    file_started: &(dyn Fn(&Path) + Sync),
    file_done: &(dyn Fn(&FileResult) + Sync),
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
            "警告：未找到 bin\\mozjpeg（cjpeg/jpegtran；已查 exe 同级及上级目录），本次使用内置 JPEG 编码回退，24MP 图片会非常慢。请把 bin\\mozjpeg 放到 exe 同级。".into(),
            2,
        );
    }
    let total = files.len();
    let workers = workers.max(1).min(total);
    let target_quality = if options.enable_compress {
        options.quality
    } else {
        100
    };
    let batch_started = Instant::now();
    log_batch_header(options, total, workers, tools.as_ref(), target_quality);
    if options.enable_log {
        log_line(
            format!("详细日志：{}", compressor_log_path().display()),
            0,
        );
    }
    let plan_started = Instant::now();
    trace(
        options,
        format!(
            "[batch] plan start files={total} outdir={} save_mode={}",
            options.outdir.display(),
            save_mode_label(options.save_mode)
        ),
    );
    let plans = plan_targets(&files, options);
    trace(
        options,
        format!(
            "[batch] plan done count={} elapsed={:.1}ms",
            plans.len(),
            plan_started.elapsed().as_secs_f64() * 1000.0
        ),
    );
    log_line(
        format!(
            "共 {} 张图片，质量 {}，{}{}，开始处理…",
            total,
            target_quality,
            if options.to_jpeg {
                "统一转为 JPG"
            } else {
                "保持原格式"
            },
            if workers > 1 {
                format!("，{workers} 线程并发")
            } else {
                String::new()
            }
        ),
        0,
    );

    let mut result = BatchResult::default();
    let mut done = 0usize;
    let mut handle = |item: FileResult, message: String, level: u8| {
        log_line(message, level);
        if item.category == 6 {
            collect_failed_file(&item.path, options, &mut log_line);
        }
        record_summary(&mut result.summary, &item);
        file_done(&item);
        result.files.push(item);
        done += 1;
        progress(done, total);
    };

    if workers <= 1 {
        for (seq, (path, plan)) in files.into_iter().zip(plans).enumerate() {
            file_started(&path);
            let processed = process_one(seq, path, options, tools.as_ref(), plan, target_quality);
            handle(processed.0, processed.1, processed.2);
        }
    } else {
        let files = Arc::new(files);
        let plans = Arc::new(plans);
        let next = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel::<WorkMessage>();
        let tools_ref = tools.as_ref();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let tx = tx.clone();
                let files = Arc::clone(&files);
                let plans = Arc::clone(&plans);
                let next = Arc::clone(&next);
                scope.spawn(move || loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= files.len() {
                        break;
                    }
                    let path = files[index].clone();
                    if tx.send(WorkMessage::Started(index)).is_err() {
                        break;
                    }
                    let processed =
                        process_one(index, path, options, tools_ref, plans[index].clone(), target_quality);
                    if tx
                        .send(WorkMessage::Finished(processed.0, processed.1, processed.2))
                        .is_err()
                    {
                        break;
                    }
                });
            }
            drop(tx);
            while let Ok(message) = rx.recv() {
                match message {
                    WorkMessage::Started(index) => file_started(&files[index]),
                    WorkMessage::Finished(item, message, level) => handle(item, message, level),
                }
            }
        });
    }
    drop(handle);
    trace(
        options,
        format!(
            "[batch] done elapsed={:.2}s ok={} bigger={} passed={} animated={} readonly={} failed={} saved_bytes={}",
            batch_started.elapsed().as_secs_f64(),
            result.summary.ok,
            result.summary.bigger,
            result.summary.passed,
            result.summary.animated,
            result.summary.readonly,
            result.summary.failed,
            result.summary.saved_bytes
        ),
    );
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
    fn concurrent_same_stem_writes_distinct_targets() {
        let dir = temp_dir("concurrent-same-stem");
        let out = dir.join("out");
        let a = dir.join("a");
        let b = dir.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let make = |tint: u8| {
            image::RgbImage::from_fn(256, 256, |x, y| {
                image::Rgb([
                    ((x * 7 + y * 13 + u32::from(tint)) & 0xff) as u8,
                    ((x * 3 + u32::from(tint)) & 0xff) as u8,
                    ((y * 5 + u32::from(tint)) & 0xff) as u8,
                ])
            })
        };
        let first = a.join("same.png");
        let second = b.join("same.png");
        make(0).save(&first).unwrap();
        make(97).save(&second).unwrap();
        let options = Options {
            source: first.clone(),
            save_mode: 2,
            outdir: out.clone(),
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
        let batch = run_files_report_concurrent(
            &options,
            vec![first, second],
            2,
            &mut log,
            &|_done: usize, _total: usize| {},
            &|_path: &Path| {},
            &|_item: &FileResult| {},
        )
        .unwrap();
        assert_eq!(batch.summary.ok, 2);
        assert_eq!(batch.files.len(), 2);
        assert!(out.join("same.jpg").is_file());
        assert!(out.join("same_2.jpg").is_file());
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

    /// 回归：文件名含 U+00A0 这类 ANSI 代码页表示不了的字符时，
    /// mozjpeg 以前会把路径里的字符换成 '?' 导致“can't open ... for reading”。
    /// 现在统一走 stdin/stdout，必须不报错。
    #[test]
    fn mozjpeg_reads_unicode_path_via_stdin() {
        if !mozjpeg_available() {
            return;
        }
        let dir = temp_dir("unicode-path");
        let src = dir.join("窄\u{00A0}空格 【测试】.jpg");
        write_jpeg(&src, 90);
        let options = Options {
            source: src.clone(),
            save_mode: 0,
            outdir: PathBuf::new(),
            to_jpeg: true,
            quality: 40,
            force: true,
            recursive: false,
            enable_compress: true,
            keep_exif: false,
            encoder: 0,
            collect_failed: false,
            faildir: PathBuf::from("dist"),
            enable_log: false,
        };
        let mut log = |_message: String, _kind: u8| {};
        let batch =
            run_files_report(&options, vec![src.clone()], &mut log, &|_done: usize, _total: usize| {})
                .unwrap();
        let result = &batch.files[0];
        assert_ne!(result.category, 6, "不应失败：{}", result.detail);
        let _ = fs::remove_dir_all(dir);
    }
}
