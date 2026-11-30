//! ⑮ 图片生成 Markdown / ⑯ TXT 转长图。
//!
//! ⑮：把目录里的图片复制到 `<输出文件夹>/appdata/Image/`，生成 `<源目录名>.md`；
//!     图片块 `![文件名](appdata/Image/...)`，可按文件夹分 `##` 小节、可附 `> 文件：` 行。
//! ⑯：把 TXT 按「每行 N 字」折行渲染成 950px 宽的白色 PNG 长图（黑字）。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use image::{Rgb, RgbImage};
use imageproc::drawing::draw_text_mut;

use crate::fsops;

const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "gif", "bmp", "webp"];

fn ext_lower(path: &Path) -> String {
    path.extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn read_text_auto(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|error| format!("读取失败 {}：{error}", path.display()))?;
    if let Ok(text) = String::from_utf8(bytes.clone()) {
        return Ok(text.trim_start_matches('\u{feff}').to_string());
    }
    let (text, _, _) = encoding_rs::GBK.decode(&bytes);
    Ok(text.trim_start_matches('\u{feff}').to_string())
}

// ---------------------------------------------------------------------------
// ⑮ 图片生成 Markdown
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MdOptions {
    pub source: PathBuf,
    /// 输出文件夹名（源目录下创建），默认「记录」
    pub folder: String,
    pub recursive: bool,
    /// md 里加 `## 文件夹名` 小节
    pub add_folder_name: bool,
    /// 图片块后加 `> 文件：原名`
    pub add_file_name: bool,
}

#[derive(Debug, Default, Clone)]
pub struct MdSummary {
    pub images: usize,
    pub copied: usize,
    pub md_path: String,
}

static RAND_COUNTER: AtomicU64 = AtomicU64::new(0);

fn random_tag() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos() as u64)
        .unwrap_or(0);
    let mut value = nanos
        .wrapping_mul(6364136223846793005)
        .wrapping_add(RAND_COUNTER.fetch_add(1, Ordering::Relaxed));
    let mut tag = String::new();
    for _ in 0..6 {
        tag.push(ALPHABET[(value % ALPHABET.len() as u64) as usize] as char);
        value /= ALPHABET.len() as u64;
    }
    tag
}

/// 收集 (相对目录, 文件名, 绝对路径)，自然排序，跳过输出目录。
fn collect_images(
    root: &Path,
    output: &Path,
    recursive: bool,
) -> Result<Vec<(String, String, PathBuf)>, String> {
    let mut images = Vec::new();
    let mut stack = vec![root.to_path_buf()];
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
                if path == output {
                    continue;
                }
                if recursive {
                    subdirs.push(path);
                }
            } else if metadata.is_file() && IMAGE_EXTS.contains(&ext_lower(&path).as_str()) {
                let relative = dir
                    .strip_prefix(root)
                    .unwrap_or(Path::new(""))
                    .to_string_lossy()
                    .replace('\\', "/");
                let relative = if relative.is_empty() {
                    ".".to_string()
                } else {
                    relative
                };
                images.push((
                    relative,
                    entry.file_name().to_string_lossy().to_string(),
                    path,
                ));
            }
        }
        subdirs.sort();
        subdirs.reverse();
        stack.extend(subdirs);
    }
    images.sort_by(|a, b| {
        fsops::natural_cmp(&a.0, &b.0).then_with(|| fsops::natural_cmp(&a.1, &b.1))
    });
    Ok(images)
}

pub fn generate_md(options: MdOptions, log: &mut impl FnMut(String, u8)) -> Result<MdSummary, String> {
    if !options.source.is_dir() {
        return Err(format!("源目录不存在：{}", options.source.display()));
    }
    let folder = options.folder.trim();
    if folder.is_empty() {
        return Err("输出文件夹名称不能为空。".into());
    }
    let root_name = options
        .source
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "图片记录".to_string());
    let output = options.source.join(folder);
    let resource = output.join("appdata").join("Image");
    fs::create_dir_all(&resource).map_err(|error| format!("创建输出目录失败：{error}"))?;
    let images = collect_images(&options.source, &output, options.recursive)?;
    if images.is_empty() {
        log("未找到图片。".into(), 0);
        return Ok(MdSummary {
            md_path: String::new(),
            ..MdSummary::default()
        });
    }

    // 分节顺序必须与 Python 一致：按「首次出现的顺序」（根目录在前，子目录随后），
    // 不能用 BTreeMap —— 按字节序排会让 "sub" 排到中文目录名前面。
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let mut copied = 0usize;
    for (relative, name, path) in &images {
        let stem = Path::new(name)
            .file_stem()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| name.clone());
        let ext = Path::new(name)
            .extension()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        let underline = if relative == "." {
            root_name.clone()
        } else {
            format!("{root_name}_{}", relative.replace('/', "_"))
        };
        let mut target_name;
        loop {
            target_name = if ext.is_empty() {
                format!("{underline}_{stem}_{}", random_tag())
            } else {
                format!("{underline}_{stem}_{}.{ext}", random_tag())
            };
            if !resource.join(&target_name).exists() {
                break;
            }
        }
        let target = resource.join(&target_name);
        if fs::copy(path, &target).is_err() {
            log(
                format!("复制失败：{}", path.file_name().unwrap_or_default().to_string_lossy()),
                2,
            );
            continue;
        }
        copied += 1;
        let url = format!("appdata/Image/{target_name}");
        let mut block = vec![format!("![{name}]({url})")];
        if options.add_file_name {
            block.push(format!("> 文件：{name}"));
        }
        block.push(String::new());
        let title = if relative == "." {
            root_name.clone()
        } else {
            relative.clone()
        };
        match sections.iter_mut().find(|(key, _)| key == &title) {
            Some((_, lines)) => lines.extend(block),
            None => sections.push((title, block)),
        }
    }

    // Python 版 md_lines 以空行开头，这里显式对齐。
    let mut text = String::from("\n");
    if options.add_folder_name {
        for (title, lines) in &sections {
            text.push_str(&format!("## {title}\n\n"));
            for line in lines {
                text.push_str(line);
                text.push('\n');
            }
        }
    } else {
        for (_, lines) in &sections {
            for line in lines {
                text.push_str(line);
                text.push('\n');
            }
        }
    }
    let md_path = output.join(format!("{root_name}.md"));
    // Python 的 md_lines 末尾只有一个空元素，join 后文件以单个换行结束；
    // 这里先把多余的尾部空行收掉再加一个换行，避免多出一整行。
    let text = format!("{}\n", text.trim_end_matches('\n'));
    // Python 用 os.linesep 写出，Windows 下是 CRLF。
    let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    fs::write(&md_path, text).map_err(|error| format!("写入 md 失败：{error}"))?;
    log(
        format!(
            "已生成：{}（复制 {} 张图片）",
            md_path.display(),
            copied
        ),
        1,
    );
    Ok(MdSummary {
        images: images.len(),
        copied,
        md_path: md_path.to_string_lossy().to_string(),
    })
}

// ---------------------------------------------------------------------------
// ⑯ TXT 转长图
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Txt2ImgOptions {
    pub source: PathBuf,
    pub output: PathBuf,
    pub font_path: PathBuf,
    pub font_size: f32,
    pub max_chars: usize,
}

#[derive(Debug, Default, Clone)]
pub struct Txt2ImgSummary {
    pub ok: usize,
    pub failed: usize,
    pub skipped: usize,
}

/// 中文折行：一行超过 max_chars 个字符就换行，优先在标点处断开。
pub fn wrap_text(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let max_chars = max_chars.max(1);
    let chars: Vec<char> = text.chars().collect();
    let mut lines = Vec::new();
    let mut current: Vec<char> = Vec::new();
    for ch in chars {
        current.push(ch);
        if current.len() >= max_chars {
            let mut split = None;
            for punc in ['，', '。', '！', '？', '；', '：', ' ', '\t'] {
                if let Some(pos) = current
                    .iter()
                    .take(max_chars)
                    .rposition(|value| *value == punc)
                {
                    if pos > max_chars / 2 {
                        split = Some(pos);
                        break;
                    }
                }
            }
            match split {
                Some(pos) => {
                    lines.push(current[..=pos].iter().collect());
                    current = current[pos + 1..].to_vec();
                }
                None => {
                    lines.push(current[..max_chars].iter().collect());
                    current = current[max_chars..].to_vec();
                }
            }
        }
    }
    if current.iter().any(|ch| !ch.is_whitespace()) {
        lines.push(current.into_iter().collect());
    }
    lines
}

fn load_font(path: &Path) -> Result<FontVec, String> {
    let data =
        fs::read(path).map_err(|error| format!("字体加载失败 {}：{error}", path.display()))?;
    FontVec::try_from_vec(data).map_err(|error| format!("字体解析失败：{error}"))
}

fn unique_png(directory: &Path, base: &str) -> PathBuf {
    let first = directory.join(format!("{base}.png"));
    if !first.exists() {
        return first;
    }
    for index in 1..10_000 {
        let candidate = directory.join(format!("{base}_{index}.png"));
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

fn render_txt(
    source: &Path,
    dest: &Path,
    font: &FontVec,
    font_size: f32,
    max_chars: usize,
) -> Result<(), String> {
    let text = read_text_auto(source)?;
    if text.trim().is_empty() {
        return Err("文件为空".into());
    }
    let mut lines: Vec<String> = Vec::new();
    for manual in text.split('\n') {
        let manual = manual.trim_end_matches('\r');
        if manual.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        lines.extend(wrap_text(manual, max_chars));
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    let scale = PxScale::from(font_size);
    let scaled = font.as_scaled(scale);
    let line_height = (scaled.height() + 6.0).ceil() as u32;
    let height = (lines.len() as u32).saturating_mul(line_height).saturating_add(20);
    let mut canvas = RgbImage::from_pixel(950, height.max(24), Rgb([255, 255, 255]));
    let mut y = 10i32;
    for line in &lines {
        if !line.is_empty() {
            draw_text_mut(
                &mut canvas,
                Rgb([0, 0, 0]),
                10,
                y,
                scale,
                font,
                line,
            );
        }
        y += line_height as i32;
    }
    canvas
        .save(dest)
        .map_err(|error| format!("保存 PNG 失败：{error}"))
}

pub fn txt_to_images(
    options: Txt2ImgOptions,
    log: &mut impl FnMut(String, u8),
) -> Result<Txt2ImgSummary, String> {
    if !options.source.is_dir() {
        return Err(format!("TXT 目录不存在：{}", options.source.display()));
    }
    if !options.font_path.is_file() {
        return Err(format!(
            "字体文件不存在：{}\n可改用 C:/Windows/Fonts/simhei.ttf 等系统中文字体",
            options.font_path.display()
        ));
    }
    let font = load_font(&options.font_path)?;
    fs::create_dir_all(&options.output).map_err(|error| format!("创建输出目录失败：{error}"))?;
    let mut files: Vec<PathBuf> = fs::read_dir(&options.source)
        .map_err(|error| format!("读取目录失败：{error}"))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && ext_lower(path) == "txt"
                && !path
                    .file_name()
                    .map(|name| name.to_string_lossy().starts_with('.'))
                    .unwrap_or(false)
        })
        .collect();
    files.sort_by(|a, b| fsops::natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    if files.is_empty() {
        log("未找到TXT文件。".into(), 0);
        return Ok(Txt2ImgSummary::default());
    }
    log(format!("共 {} 个TXT文件，开始转换…", files.len()), 0);
    let mut summary = Txt2ImgSummary::default();
    for path in files {
        let label = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        let base = path
            .file_stem()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| "image".to_string());
        let dest = unique_png(&options.output, &base);
        match render_txt(&path, &dest, &font, options.font_size, options.max_chars) {
            Ok(()) => {
                summary.ok += 1;
                log(format!("✔ {label} → {}", dest.file_name().unwrap_or_default().to_string_lossy()), 0);
            }
            Err(message) if message == "文件为空" => {
                summary.skipped += 1;
                log(format!("跳过·空文件　{label}"), 0);
            }
            Err(message) => {
                summary.failed += 1;
                log(format!("✘ {label}：{message}"), 2);
            }
        }
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ft-docs-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn wraps_at_punctuation_within_limit() {
        let text = "这是一个很长的句子，用来测试中文折行是否在标点处断开，而不是硬切。";
        let lines = wrap_text(text, 10);
        assert!(lines.len() >= 3);
        assert!(lines.iter().all(|line| line.chars().count() <= 10));
        assert_eq!(lines.concat(), text);
    }

    #[test]
    fn keeps_blank_lines() {
        let lines = wrap_text("", 10);
        assert!(lines.is_empty());
    }

    #[test]
    fn generates_md_with_sections_and_copies_images() {
        let dir = temp_dir("md");
        fs::create_dir_all(dir.join("sub")).unwrap();
        image::RgbImage::from_pixel(4, 4, Rgb([1, 2, 3]))
            .save(dir.join("a.png"))
            .unwrap();
        image::RgbImage::from_pixel(4, 4, Rgb([4, 5, 6]))
            .save(dir.join("sub").join("b.jpg"))
            .unwrap();
        let mut lines = Vec::new();
        let summary = generate_md(
            MdOptions {
                source: dir.clone(),
                folder: "记录".into(),
                recursive: true,
                add_folder_name: true,
                add_file_name: true,
            },
            &mut |message, _| lines.push(message),
        )
        .unwrap();
        assert_eq!(summary.copied, 2);
        let md = fs::read_to_string(dir.join("记录").join(format!(
            "{}.md",
            dir.file_name().unwrap().to_string_lossy()
        )))
        .unwrap();
        assert!(md.contains("## "));
        assert!(md.contains("> 文件：a.png"));
        assert!(md.contains("appdata/Image/"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn renders_txt_to_png() {
        let dir = temp_dir("txt2img");
        let font = PathBuf::from("C:/Windows/Fonts/simhei.ttf");
        if !font.is_file() {
            return;
        }
        fs::write(dir.join("a.txt"), "第一行\n\n第二行").unwrap();
        let summary = txt_to_images(
            Txt2ImgOptions {
                source: dir.clone(),
                output: dir.join("out"),
                font_path: font,
                font_size: 16.0,
                max_chars: 50,
            },
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(summary.ok, 1);
        let png = dir.join("out").join("a.png");
        assert!(png.is_file());
        let image = image::open(&png).unwrap();
        assert_eq!(image.width(), 950);
        let _ = fs::remove_dir_all(dir);
    }
}
