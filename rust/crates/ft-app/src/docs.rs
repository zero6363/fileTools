//! ⑮ 图片生成 Markdown / ⑯ TXT 转长图。
//!
//! ⑮：把目录里的图片复制到 `<输出文件夹>/appdata/Image/`，生成 `<源目录名>.md`；
//!     图片块 `![文件名](appdata/Image/...)`，可按文件夹分 `##` 小节、可附 `> 文件：` 行。
//! ⑯：把 TXT 按「每行 N 字」折行渲染成自动宽度的白色 PNG 长图（黑字）。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use image::{Rgb, RgbImage};
use imageproc::drawing::{draw_text_mut, text_size};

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

// ------------------------- 已有 md 的增量更新 -------------------------

const MD_FILE_NOTE_PREFIX: &str = "> 文件：";

fn md_block(name: &str, url: &str, add_file_name: bool) -> Vec<String> {
    let mut lines = vec![format!("![{name}]({url})")];
    if add_file_name {
        lines.push(format!("{MD_FILE_NOTE_PREFIX}{name}"));
    }
    lines.push(String::new());
    lines
}

fn display_folder(root_name: &str, relative: &str) -> String {
    if relative == "." {
        root_name.to_string()
    } else {
        relative.to_string()
    }
}

fn rel_underline(root_name: &str, relative: &str) -> String {
    if relative == "." {
        root_name.to_string()
    } else {
        format!("{root_name}_{}", relative.replace('/', "_"))
    }
}

fn md_section_title(line: &str) -> Option<String> {
    let rest = line.strip_prefix("##")?;
    if !rest.starts_with(|value: char| value.is_whitespace()) {
        return None;
    }
    let title = rest.trim();
    if title.is_empty() {
        return None;
    }
    Some(title.to_string())
}

fn md_image_line(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim_end();
    if !trimmed.starts_with("![") || !trimmed.ends_with(')') {
        return None;
    }
    let index = trimmed.find("](")?;
    if index < 2 {
        return None;
    }
    let alt = &trimmed[2..index];
    let url = &trimmed[index + 2..trimmed.len() - 1];
    Some((alt.trim().to_string(), url.trim().to_string()))
}

fn split_ext(name: &str) -> (String, String) {
    match name.rfind('.') {
        Some(pos) if pos > 0 => (name[..pos].to_string(), name[pos..].to_string()),
        _ => (name.to_string(), String::new()),
    }
}

/// 从图片地址反推「目录前缀」；用户手工改过地址时返回 None，交给文件名兜底。
fn ref_folder_underline(url: &str, filename: &str) -> Option<String> {
    const PREFIX: &str = "appdata/Image/";
    let rest = url.strip_prefix(PREFIX)?;
    let (stem, ext) = split_ext(filename);
    let marker = format!("_{stem}_");
    let pos = rest.rfind(&marker)?;
    let tail = &rest[pos + marker.len()..];
    if tail.chars().count() != 6 + ext.chars().count() || !tail.ends_with(&ext) {
        return None;
    }
    Some(rest[..pos].to_string())
}

#[derive(Debug, Clone)]
struct MdRecord {
    start: usize,
    end: usize,
    filename: String,
    url: String,
    section: Option<String>,
}

fn parse_md(lines: &[String]) -> (Vec<MdRecord>, Vec<(String, usize, usize)>) {
    let mut headings: Vec<(usize, String)> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if let Some(title) = md_section_title(line) {
            headings.push((index, title));
        }
    }
    let mut sections: Vec<(String, usize, usize)> = Vec::new();
    for (order, (index, title)) in headings.iter().enumerate() {
        let end = headings
            .get(order + 1)
            .map(|(value, _)| *value)
            .unwrap_or(lines.len());
        match sections.iter_mut().find(|(name, _, _)| name == title) {
            Some(slot) => {
                slot.1 = slot.1.min(*index);
                slot.2 = slot.2.max(end);
            }
            None => sections.push((title.clone(), *index, end)),
        }
    }

    let mut records = Vec::new();
    let mut current: Option<String> = None;
    let mut heading_index = 0usize;
    for (index, line) in lines.iter().enumerate() {
        while heading_index < headings.len() && headings[heading_index].0 <= index {
            current = Some(headings[heading_index].1.clone());
            heading_index += 1;
        }
        let Some((filename, url)) = md_image_line(line) else {
            continue;
        };
        let mut end = index + 1;
        if end < lines.len() && lines[end].trim_start().starts_with(MD_FILE_NOTE_PREFIX) {
            end += 1;
        }
        if end < lines.len() && !lines[end].trim().is_empty() {
            end += 1;
        }
        records.push(MdRecord {
            start: index,
            end,
            filename,
            url,
            section: current.clone(),
        });
    }
    (records, sections)
}

/// 按文件名插到「排在它后面的第一张已被引用的图」上方；没有就插到小节末尾。
fn insert_before_next(ordered: &[&MdRecord], name: &str, section_end: usize) -> usize {
    let pos = ordered
        .partition_point(|record| fsops::natural_cmp(&record.filename, name).is_le());
    if pos < ordered.len() {
        ordered[pos].start
    } else {
        section_end
    }
}

fn copy_image(
    resource: &Path,
    underline: &str,
    name: &str,
    source: &Path,
) -> Result<String, String> {
    let (stem, ext) = split_ext(name);
    loop {
        let target_name = format!("{underline}_{stem}_{}{ext}", random_tag());
        let target = resource.join(&target_name);
        if fsops::path_exists(&target) {
            continue;
        }
        fs::copy(source, &target).map_err(|error| format!("{error}"))?;
        return Ok(format!("appdata/Image/{target_name}"));
    }
}

fn update_md(
    options: &MdOptions,
    images: &[(String, String, PathBuf)],
    root_name: &str,
    resource: &Path,
    md_path: &Path,
    log: &mut impl FnMut(String, u8),
) -> Result<MdSummary, String> {
    let raw = fs::read(md_path).map_err(|error| format!("读取 md 失败：{error}"))?;
    let has_bom = raw.starts_with(&[0xEF, 0xBB, 0xBF]);
    let text = match std::str::from_utf8(&raw) {
        Ok(value) => value.trim_start_matches('\u{feff}').to_string(),
        Err(_) => {
            let (value, _, _) = encoding_rs::GBK.decode(&raw);
            value.trim_start_matches('\u{feff}').to_string()
        }
    };
    let newline = if raw.windows(2).any(|pair| pair == b"\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut lines: Vec<String> = text.lines().map(|line| line.to_string()).collect();

    let (records, sections) = parse_md(&lines);
    let mut referenced: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    let mut loose: std::collections::HashSet<String> = std::collections::HashSet::new();
    for record in &records {
        match ref_folder_underline(&record.url, &record.filename) {
            Some(folder) => {
                referenced.insert((folder, record.filename.clone()));
            }
            None => {
                loose.insert(record.filename.clone());
            }
        }
    }

    let mut new_items: Vec<&(String, String, PathBuf)> = Vec::new();
    for entry in images {
        let underline = rel_underline(root_name, &entry.0);
        if referenced.contains(&(underline, entry.1.clone())) || loose.contains(&entry.1) {
            continue;
        }
        new_items.push(entry);
    }
    if new_items.is_empty() {
        log(
            format!(
                "更新模式：没有新增图片（已引用 {} 张），Markdown 未改动。",
                records.len()
            ),
            0,
        );
        return Ok(MdSummary {
            images: images.len(),
            copied: 0,
            md_path: md_path.to_string_lossy().to_string(),
        });
    }

    let mut by_section: Vec<(Option<String>, Vec<&MdRecord>)> = Vec::new();
    for record in &records {
        match by_section
            .iter_mut()
            .find(|(title, _)| *title == record.section)
        {
            Some((_, list)) => list.push(record),
            None => by_section.push((record.section.clone(), vec![record])),
        }
    }

    let section_mode = !sections.is_empty();
    let mut inserts: std::collections::BTreeMap<usize, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut new_sections: Vec<(String, Vec<String>)> = Vec::new();
    let mut copied = 0usize;
    for entry in &new_items {
        let (relative, name, path) = (&entry.0, &entry.1, &entry.2);
        let underline = rel_underline(root_name, relative);
        let url = match copy_image(resource, &underline, name, path) {
            Ok(value) => value,
            Err(error) => {
                log(format!("复制失败：{name}（{error}）"), 2);
                continue;
            }
        };
        copied += 1;
        let block = md_block(name, &url, options.add_file_name);
        let folder_title = display_folder(root_name, relative);
        if !section_mode {
            let mut ordered: Vec<&MdRecord> = records.iter().collect();
            ordered.sort_by(|a, b| fsops::natural_cmp(&a.filename, &b.filename));
            let index = insert_before_next(&ordered, name, lines.len());
            inserts.entry(index).or_default().extend(block);
        } else if let Some((_, _, end)) = sections.iter().find(|(title, _, _)| title == &folder_title)
        {
            let mut ordered: Vec<&MdRecord> = by_section
                .iter()
                .find(|(title, _)| title.as_deref() == Some(folder_title.as_str()))
                .map(|(_, list)| list.clone())
                .unwrap_or_default();
            ordered.sort_by(|a, b| fsops::natural_cmp(&a.filename, &b.filename));
            let index = insert_before_next(&ordered, name, *end);
            inserts.entry(index).or_default().extend(block);
        } else {
            match new_sections
                .iter_mut()
                .find(|(title, _)| title == &folder_title)
            {
                Some((_, list)) => list.extend(block),
                None => new_sections.push((folder_title, block)),
            }
        }
    }

    // 从后往前插，行号不会互相影响
    for (index, block) in inserts.iter().rev() {
        let at = (*index).min(lines.len());
        lines.splice(at..at, block.iter().cloned());
    }

    if !new_sections.is_empty() {
        if lines
            .last()
            .map(|line| !line.trim().is_empty())
            .unwrap_or(false)
        {
            lines.push(String::new());
        }
        new_sections.sort_by(|a, b| fsops::natural_cmp(&a.0, &b.0));
        if options.add_folder_name {
            for (title, block) in new_sections {
                lines.push(format!("## {title}"));
                lines.push(String::new());
                lines.extend(block);
            }
        } else {
            for (_, block) in new_sections {
                lines.extend(block);
            }
        }
    }

    let mut data: Vec<u8> = Vec::new();
    if has_bom {
        data.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    data.extend_from_slice(lines.join(newline).as_bytes());
    fs::write(md_path, data).map_err(|error| format!("写入 md 失败：{error}"))?;

    log(
        format!(
            "更新模式：新增 {} 张图片，已按文件名顺序插入；原有 {} 张保持不变。",
            new_items.len(),
            records.len()
        ),
        1,
    );
    for entry in new_items.iter().take(20) {
        log(format!("  + {}", entry.1), 0);
    }
    if new_items.len() > 20 {
        log(format!("  ...（其余 {} 张见 md）", new_items.len() - 20), 0);
    }

    Ok(MdSummary {
        images: images.len(),
        copied,
        md_path: md_path.to_string_lossy().to_string(),
    })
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

    let md_path = output.join(format!("{root_name}.md"));
    // 已有非空 md：只追加新增图片，保留用户手写内容（与 Python 一致）
    let exists = fs::metadata(&md_path)
        .map(|meta| meta.len() > 0)
        .unwrap_or(false);
    if exists {
        log("检测到已有 Markdown，进入更新模式（只追加新增图片）...".into(), 0);
        return update_md(&options, &images, &root_name, &resource, &md_path, log);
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
            if !fsops::path_exists(&resource.join(&target_name)) {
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

/// 按实际像素宽度再折一次，处理超长英文单词、超大字号或用户把每行字数调得很大的情况。
/// 优先在空格、标点和中文字符边界断开；只有找不到合适断点时才硬切。
fn wrap_text_by_pixels(
    text: &str,
    scale: PxScale,
    font: &FontVec,
    max_width: u32,
) -> Vec<String> {
    let max_width = max_width.max(32);
    if text.is_empty() {
        return vec![String::new()];
    }
    if text_size(scale, font, text).0 <= max_width {
        return vec![text.to_string()];
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lines = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let mut end = start + 1;
        let mut last_break = None;
        while end <= chars.len() {
            let candidate: String = chars[start..end].iter().collect();
            if text_size(scale, font, &candidate).0 > max_width {
                break;
            }
            let ch = chars[end - 1];
            if ch.is_whitespace() || "，。！？；：、,.!?;:".contains(ch) {
                last_break = Some(end);
            }
            end += 1;
        }
        if end > chars.len() {
            end = chars.len();
        }
        if end <= start {
            end = start + 1;
        }
        if end < chars.len() {
            if let Some(brk) = last_break {
                // 断点太靠前会让每行过短，保留至少一半容量。
                if brk > start + (end - start) / 2 {
                    end = brk;
                }
            }
        }
        let line: String = chars[start..end].iter().collect();
        lines.push(line.trim_end().to_string());
        start = end;
        while start < chars.len() && chars[start] == '\n' {
            start += 1;
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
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
    if !fsops::path_exists(&first) {
        return first;
    }
    for index in 1..10_000 {
        let candidate = directory.join(format!("{base}_{index}.png"));
        if !fsops::path_exists(&candidate) {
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
    let scale = PxScale::from(font_size.max(6.0));
    let scaled = font.as_scaled(scale);
    let line_height = (scaled.height() + 6.0).ceil() as u32;
    let max_canvas_width = 4096u32;
    let mut lines: Vec<String> = Vec::new();
    for manual in text.split('\n') {
        let manual = manual.trim_end_matches('\r');
        if manual.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        // 先按用户设定的“每行字数”做语义折行，长句优先在标点处断开；
        // 再按真实像素宽度兜底，避免大字号/英文长单词把画布撑爆。
        for logical in wrap_text(manual, max_chars.max(1)) {
            lines.extend(wrap_text_by_pixels(
                &logical,
                scale,
                font,
                max_canvas_width - 20,
            ));
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    // 短句不强行铺满固定宽度；按最长行自动加宽，最小 480px，上限 4096px。
    let longest = lines
        .iter()
        .map(|line| text_size(scale, font, line).0)
        .max()
        .unwrap_or(0);
    let width = (longest.saturating_add(20)).max(480).min(max_canvas_width);
    let height = (lines.len() as u32)
        .saturating_mul(line_height)
        .saturating_add(20);
    let mut canvas = RgbImage::from_pixel(width, height.max(24), Rgb([255, 255, 255]));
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
    // 若最长行仍超过画布（理论上已被像素折行兜底），裁掉多余部分而不是写出损坏 PNG。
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
    fn txt2img_auto_width_follows_content() {
        let dir = temp_dir("txt2img_width");
        let font = PathBuf::from("C:/Windows/Fonts/simhei.ttf");
        if !font.is_file() {
            return;
        }
        let long = "这是一行用来测试自动宽度和长句适配的中文".repeat(8);
        fs::write(dir.join("long.txt"), &long).unwrap();
        let summary = txt_to_images(
            Txt2ImgOptions {
                source: dir.clone(),
                output: dir.join("out"),
                font_path: font.clone(),
                font_size: 16.0,
                max_chars: 200,
            },
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(summary.ok, 1);
        let long_png = image::open(dir.join("out").join("long.png")).unwrap();
        assert!(long_png.width() > 950, "width={}", long_png.width());
        assert!(long_png.width() <= 4096);

        fs::write(dir.join("short.txt"), "短句").unwrap();
        txt_to_images(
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
        let short_png = image::open(dir.join("out").join("short.png")).unwrap();
        assert!(short_png.width() < long_png.width());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn md_update_appends_new_images_without_duplicates() {
        let dir = temp_dir("md_append");
        image::RgbImage::from_pixel(4, 4, Rgb([1, 2, 3]))
            .save(dir.join("a.png"))
            .unwrap();
        let options = MdOptions {
            source: dir.clone(),
            folder: "记录".into(),
            recursive: false,
            add_folder_name: false,
            add_file_name: true,
        };
        generate_md(options.clone(), &mut |_, _| {}).unwrap();
        let md_path = dir.join("记录").join(format!(
            "{}.md",
            dir.file_name().unwrap().to_string_lossy()
        ));
        let mut md = fs::read_to_string(&md_path).unwrap();
        md.push_str("\n手写备注\n");
        fs::write(&md_path, md).unwrap();
        image::RgbImage::from_pixel(4, 4, Rgb([4, 5, 6]))
            .save(dir.join("b.png"))
            .unwrap();
        generate_md(options, &mut |_, _| {}).unwrap();
        let updated = fs::read_to_string(&md_path).unwrap();
        assert!(updated.contains("手写备注"));
        assert_eq!(updated.matches("![a.png]").count(), 1);
        assert_eq!(updated.matches("![b.png]").count(), 1);
        let _ = fs::remove_dir_all(dir);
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
    fn parses_image_line_and_folder_prefix() {
        assert_eq!(
            md_image_line("![a.jpg](appdata/Image/样本_a_ABC123.jpg)  "),
            Some((
                "a.jpg".to_string(),
                "appdata/Image/样本_a_ABC123.jpg".to_string()
            ))
        );
        assert_eq!(md_image_line("普通文字"), None);
        assert_eq!(
            ref_folder_underline("appdata/Image/样本_sub_a_ABC123.jpg", "a.jpg"),
            Some("样本_sub".to_string())
        );
        assert_eq!(
            ref_folder_underline("appdata/Image/样本_a_ABC12.jpg", "a.jpg"),
            None
        );
        assert_eq!(ref_folder_underline("其他/位置.jpg", "a.jpg"), None);
    }

    #[test]
    fn parses_sections_and_records() {
        let lines: Vec<String> = [
            "## 样本",
            "",
            "![p0.jpg](appdata/Image/样本_p0_ABC123.jpg)",
            "> 文件：p0.jpg",
            "",
            "备注",
            "## sub",
            "![q.jpg](appdata/Image/样本_sub_q_ZZZ999.jpg)",
        ]
        .iter()
        .map(|line| line.to_string())
        .collect();
        let (records, sections) = parse_md(&lines);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].start, 2);
        assert_eq!(records[0].end, 4);
        assert_eq!(records[0].section.as_deref(), Some("样本"));
        assert_eq!(records[1].section.as_deref(), Some("sub"));
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0], ("样本".to_string(), 0, 6));
        assert_eq!(sections[1], ("sub".to_string(), 6, 8));
    }

    #[test]
    fn insert_position_follows_natural_order() {
        let record = |name: &str, start: usize| MdRecord {
            start,
            end: start + 1,
            filename: name.to_string(),
            url: String::new(),
            section: None,
        };
        let first = record("p1.jpg", 3);
        let second = record("p10.jpg", 7);
        let ordered: Vec<&MdRecord> = vec![&first, &second];
        // p2 排在 p1 之后、p10 之前 → 插到 p10 那行的上方
        assert_eq!(insert_before_next(&ordered, "p2.jpg", 99), 7);
        // p11 排在最后 → 插到小节末尾
        assert_eq!(insert_before_next(&ordered, "p11.jpg", 99), 99);
        // p0 排在最前 → 插到 p1 上方
        assert_eq!(insert_before_next(&ordered, "p0.jpg", 99), 3);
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
        assert!(image.width() >= 480, "width={}", image.width());
        let _ = fs::remove_dir_all(dir);
    }
}
