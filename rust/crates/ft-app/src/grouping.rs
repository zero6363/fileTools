use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Local};
use crate::fsops;

pub const ALL_FILES: &str = "*";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Size,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupMode {
    Count,
    YearMonth,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub mode: GroupMode,
    pub source: PathBuf,
    /// 为 true 时遍历所有层级子目录；false 只处理根目录这一层。
    pub recursive: bool,
    pub suffix: String,
    pub per_group: usize,
    pub prefix: String,
    pub sort: SortKey,
    pub descending: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub files: usize,
    pub moved: usize,
    pub skipped: usize,
    pub failed: usize,
    pub folders: usize,
}

pub type LogFn<'a> = &'a mut dyn FnMut(String, u8);

pub fn clean_value(value: &str) -> String {
    value
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string()
}

pub fn normalize_suffix(value: &str) -> String {
    let value = clean_value(value);
    if value.is_empty()
        || matches!(
            value.as_str(),
            "*" | "*.*" | ".*" | "全部" | "所有" | "所有文件" | "全部文件"
        )
    {
        return ALL_FILES.to_string();
    }
    let mut suffix = value;
    if let Some(stripped) = suffix.strip_prefix('*') {
        suffix = stripped.to_string();
    }
    if !suffix.starts_with('.') {
        suffix.insert(0, '.');
    }
    suffix
}

pub fn prefix_from_suffix(value: &str) -> String {
    let value = clean_value(value);
    if value.is_empty()
        || matches!(
            value.as_str(),
            "*" | "*.*" | ".*" | "全部" | "所有" | "所有文件" | "全部文件"
        )
    {
        return "Group".to_string();
    }
    let trimmed = value.strip_prefix('*').unwrap_or(&value);
    let prefix = trimmed.trim_start_matches('.').trim();
    if prefix.is_empty() {
        "Group".to_string()
    } else {
        prefix.to_string()
    }
}

pub fn normalize_prefix(value: &str) -> Result<String, String> {
    let prefix = clean_value(value);
    if prefix.is_empty() {
        return Ok("Group".to_string());
    }
    if prefix == "." || prefix == ".." {
        return Err("文件夹前缀不能是 . 或 ..".to_string());
    }
    if prefix
        .chars()
        .any(|ch| matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err("文件夹前缀不能包含 \\ / : * ? \" < > |".to_string());
    }
    if prefix.ends_with('.') || prefix.ends_with(' ') {
        return Err("文件夹前缀不能以点或空格结尾".to_string());
    }
    Ok(prefix)
}

pub fn validate_source(source: &str) -> Result<PathBuf, String> {
    let cleaned = clean_value(source);
    if cleaned.is_empty() {
        return Err("请填写有效的源目录".to_string());
    }
    let path = PathBuf::from(&cleaned);
    if !path.is_dir() {
        return Err(format!("源目录不存在或不是文件夹：{cleaned}"));
    }
    Ok(path)
}

fn suffix_desc(suffix: &str) -> String {
    if suffix == ALL_FILES {
        "不限制后缀".to_string()
    } else {
        format!("后缀 {suffix}")
    }
}

fn empty_message(suffix: &str) -> String {
    if suffix == ALL_FILES {
        "未找到任何文件（目录内没有文件），无需处理。".to_string()
    } else {
        format!("未找到匹配的文件（筛选条件：{suffix}），无需处理。")
    }
}

fn sort_desc(sort: SortKey, descending: bool) -> String {
    let key = match sort {
        SortKey::Name => "文件名",
        SortKey::Size => "文件大小",
    };
    format!("{key}{}", if descending { "降序" } else { "升序" })
}

fn list_files(
    source: &Path,
    suffix: &str,
    sort: SortKey,
    descending: bool,
    recursive: bool,
) -> Result<Vec<String>, String> {
    let match_all = suffix.is_empty() || suffix == ALL_FILES;
    let suffix_lower = suffix.to_lowercase();
    let mut names = Vec::new();

    fn visit_dir(dir: &Path, source: &Path, recursive: bool, match_all: bool, suffix_lower: &str, names: &mut Vec<String>) {
        let Ok(read_dir) = fs::read_dir(dir) else { return };
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Ok(metadata) = fs::metadata(&path) else { continue };
            if metadata.is_dir() {
                if recursive {
                    visit_dir(&path, source, recursive, match_all, suffix_lower, names);
                }
                continue;
            }
            if !metadata.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if !match_all && !name.to_lowercase().ends_with(&suffix_lower) {
                continue;
            }
            let rel = path
                .strip_prefix(source)
                .unwrap_or(Path::new(&name))
                .to_string_lossy()
                .replace('\\', "/");
            names.push(rel);
        }
    }

    visit_dir(source, source, recursive, match_all, &suffix_lower, &mut names);

    names.sort();
    match sort {
        SortKey::Name => {
            if descending {
                names.sort_by(|a, b| b.cmp(a));
            }
        }
        SortKey::Size => {
            let mut records: Vec<(String, u64)> = names
                .into_iter()
                .map(|name| {
                    let size = fs::metadata(source.join(&name))
                        .map(|meta| meta.len())
                        .unwrap_or(0);
                    (name, size)
                })
                .collect();
            records.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            if descending {
                records.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            }
            names = records.into_iter().map(|item| item.0).collect();
        }
    }
    Ok(names)
}

fn log_summary(log: &mut dyn FnMut(String, u8), mode: GroupMode, summary: &Summary) {
    let verb = match mode {
        GroupMode::Count => "分组完成",
        GroupMode::YearMonth => "年月分组完成",
    };
    let mut message = match mode {
        GroupMode::Count => format!(
            "{verb}：共移动 {} 个文件，跳过同名 {} 个，生成 {} 个文件夹。",
            summary.moved, summary.skipped, summary.folders
        ),
        GroupMode::YearMonth => format!(
            "{verb}：共移动 {} 个文件，跳过同名 {} 个，归入 {} 个月份文件夹。",
            summary.moved, summary.skipped, summary.folders
        ),
    };
    if summary.failed > 0 {
        message.push_str(&format!("失败 {} 个。", summary.failed));
    }
    log(message, if summary.failed > 0 { 2 } else { 1 });
}

pub fn status_text(mode: GroupMode, summary: &Summary) -> String {
    if summary.files == 0 {
        return "未找到匹配文件".to_string();
    }
    let mut text = match mode {
        GroupMode::Count => format!(
            "完成：移动 {} 个，跳过同名 {} 个，生成 {} 个文件夹",
            summary.moved, summary.skipped, summary.folders
        ),
        GroupMode::YearMonth => format!(
            "完成：移动 {} 个，跳过同名 {} 个，归入 {} 个月份文件夹",
            summary.moved, summary.skipped, summary.folders
        ),
    };
    if summary.failed > 0 {
        text.push_str(&format!("，失败 {} 个", summary.failed));
    }
    text
}

pub fn run(options: Options, log: LogFn) -> Result<Summary, String> {
    match options.mode {
        GroupMode::Count => run_count(options, log),
        GroupMode::YearMonth => run_year_month(options, log),
    }
}

fn run_count(options: Options, log: LogFn) -> Result<Summary, String> {
    let suffix = normalize_suffix(&options.suffix);
    let prefix = normalize_prefix(&options.prefix)?;
    let per_group = options.per_group.clamp(1, 1_000_000);
    let files = list_files(&options.source, &suffix, options.sort, options.descending, options.recursive)?;

    if files.is_empty() {
        log(empty_message(&suffix), 0);
        return Ok(Summary::default());
    }

    let total_groups = files.len().div_ceil(per_group);
    log(
        format!(
            "共找到 {} 个文件（{}），按{}排序后，每组 {} 个分为 {} 组（文件夹名前缀 {}_）...",
            files.len(),
            suffix_desc(&suffix),
            sort_desc(options.sort, options.descending),
            per_group,
            total_groups,
            prefix
        ),
        0,
    );

    for group_index in 1..=total_groups {
        let group_dir = options.source.join(format!("{prefix}_{group_index}"));
        if fsops::path_exists(&group_dir) && !group_dir.is_dir() {
            return Err(format!(
                "目标路径已被同名文件占用，无法创建文件夹：{}",
                group_dir.display()
            ));
        }
    }

    let mut summary = Summary {
        files: files.len(),
        ..Summary::default()
    };

    for group_index in 1..=total_groups {
        let group_dir = options.source.join(format!("{prefix}_{group_index}"));
        let start = (group_index - 1) * per_group;
        let end = (group_index * per_group).min(files.len());
        let chunk = &files[start..end];
        match fs::create_dir_all(&group_dir) {
            Ok(()) => summary.folders += 1,
            Err(err) => {
                summary.failed += chunk.len();
                log(
                    format!("创建文件夹失败：{}（{err}）", group_dir.display()),
                    2,
                );
                continue;
            }
        }

        for name in chunk {
            let source_path = options.source.join(name);
            let target_path = group_dir.join(name);
            if let Some(parent) = target_path.parent() {
                if let Err(err) = fs::create_dir_all(parent) {
                    summary.failed += 1;
                    log(format!("  创建目标目录失败：{}（{err}）", parent.display()), 2);
                    continue;
                }
            }
            if fsops::path_exists(&target_path) {
                summary.skipped += 1;
                log(
                    format!("  跳过（分组文件夹内已存在同名文件，防止覆盖）：{name}"),
                    2,
                );
                continue;
            }
            match fs::rename(&source_path, &target_path) {
                Ok(()) => summary.moved += 1,
                Err(err) => {
                    summary.failed += 1;
                    log(format!("  移动失败：{name} -> {err}"), 2);
                }
            }
        }
        log(
            format!(
                "  {}：本组 {} 个文件",
                group_dir
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_else(|| format!("{prefix}_{group_index}")),
                chunk.len()
            ),
            0,
        );
    }

    log_summary(log, GroupMode::Count, &summary);
    Ok(summary)
}

fn run_year_month(options: Options, log: LogFn) -> Result<Summary, String> {
    let suffix = normalize_suffix(&options.suffix);
    let files = list_files(&options.source, &suffix, SortKey::Name, false, options.recursive)?;

    if files.is_empty() {
        log(empty_message(&suffix), 0);
        return Ok(Summary::default());
    }

    log(
        format!(
            "共找到 {} 个文件（{}），按修改时间归入 年-月 文件夹...",
            files.len(),
            suffix_desc(&suffix)
        ),
        0,
    );

    let mut summary = Summary {
        files: files.len(),
        ..Summary::default()
    };
    let mut folders = HashSet::new();

    for name in &files {
        let source_path = options.source.join(name);
        let modified = match fs::metadata(&source_path).and_then(|meta| meta.modified()) {
            Ok(time) => time,
            Err(err) => {
                summary.failed += 1;
                log(format!("  读取修改时间失败：{name} -> {err}"), 2);
                continue;
            }
        };
        let folder_name = format_year_month(modified);
        let folder_path = options.source.join(&folder_name);

        if !folders.contains(&folder_name) {
            if fsops::path_exists(&folder_path) && !folder_path.is_dir() {
                summary.failed += 1;
                log(
                    format!("目标路径已被同名文件占用，跳过：{name} -> {folder_name}"),
                    2,
                );
                continue;
            }
            match fs::create_dir_all(&folder_path) {
                Ok(()) => {
                    folders.insert(folder_name.clone());
                    summary.folders += 1;
                    log(format!("  已创建文件夹：{folder_name}"), 0);
                }
                Err(err) => {
                    summary.failed += 1;
                    log(format!("  创建文件夹失败：{folder_name}（{err}）"), 2);
                    continue;
                }
            }
        }

        let target_path = folder_path.join(name);
        if let Some(parent) = target_path.parent() {
            if let Err(err) = fs::create_dir_all(parent) {
                summary.failed += 1;
                log(format!("  创建目标目录失败：{}（{err}）", parent.display()), 2);
                continue;
            }
        }
        if fsops::path_exists(&target_path) {
            summary.skipped += 1;
            log(
                format!("  跳过（{folder_name} 内已存在同名文件，防止覆盖）：{name}"),
                2,
            );
            continue;
        }
        match fs::rename(&source_path, &target_path) {
            Ok(()) => {
                summary.moved += 1;
                if summary.moved % 500 == 0 {
                    log(
                        format!("  已移动 {}/{} ...", summary.moved, files.len()),
                        0,
                    );
                }
            }
            Err(err) => {
                summary.failed += 1;
                log(format!("  移动失败：{name} -> {err}"), 2);
            }
        }
    }

    log_summary(log, GroupMode::YearMonth, &summary);
    Ok(summary)
}

fn format_year_month(time: SystemTime) -> String {
    let local: DateTime<Local> = DateTime::from(time);
    local.format("%Y-%m").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, UNIX_EPOCH};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "ft-grouping-test-{name}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn file(&self, name: &str, bytes: &[u8]) {
            let mut file = fs::File::create(self.path.join(name)).unwrap();
            file.write_all(bytes).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn capture(options: Options) -> (Summary, Vec<String>) {
        let mut messages = Vec::new();
        let summary = run(options, &mut |message, _level| messages.push(message)).unwrap();
        (summary, messages)
    }

    #[test]
    fn normalizes_suffix_and_prefix() {
        assert_eq!(normalize_suffix(""), "*");
        assert_eq!(normalize_suffix("*"), "*");
        assert_eq!(normalize_suffix("*.jpg"), ".jpg");
        assert_eq!(normalize_suffix("JPG"), ".JPG");
        assert_eq!(prefix_from_suffix(".jpg"), "jpg");
        assert_eq!(prefix_from_suffix("*"), "Group");
    }

    #[test]
    fn groups_by_count_and_keeps_leftover_group() {
        let dir = TempDir::new("count");
        for name in ["a.jpg", "b.jpg", "c.jpg", "d.jpg", "e.jpg"] {
            dir.file(name, b"x");
        }
        let options = Options {
            mode: GroupMode::Count,
            source: dir.path.clone(),
            recursive: false,
            suffix: ".jpg".into(),
            per_group: 2,
            prefix: "jpg".into(),
            sort: SortKey::Name,
            descending: false,
        };
        let (summary, messages) = capture(options);
        assert_eq!(summary.files, 5);
        assert_eq!(summary.moved, 5);
        assert_eq!(summary.folders, 3);
        assert!(dir.path.join("jpg_1/a.jpg").exists());
        assert!(dir.path.join("jpg_3/e.jpg").exists());
        assert!(messages.iter().any(|line| line.contains("分为 3 组")));
    }

    #[test]
    fn filters_suffix_and_skips_existing_target() {
        let dir = TempDir::new("skip");
        dir.file("a.jpg", b"new");
        dir.file("b.png", b"keep");
        fs::create_dir_all(dir.path.join("pic_1")).unwrap();
        dir.file("pic_1/a.jpg", b"old");
        let options = Options {
            mode: GroupMode::Count,
            source: dir.path.clone(),
            recursive: false,
            suffix: ".jpg".into(),
            per_group: 1,
            prefix: "pic".into(),
            sort: SortKey::Name,
            descending: false,
        };
        let (summary, _) = capture(options);
        assert_eq!(summary.files, 1);
        assert_eq!(summary.moved, 0);
        assert_eq!(summary.skipped, 1);
        assert_eq!(
            fs::read_to_string(dir.path.join("pic_1/a.jpg")).unwrap(),
            "old"
        );
        assert_eq!(fs::read_to_string(dir.path.join("a.jpg")).unwrap(), "new");
        assert!(dir.path.join("b.png").exists());
    }

    #[test]
    fn sorts_by_size_descending_before_grouping() {
        let dir = TempDir::new("size");
        dir.file("small.bin", b"1");
        dir.file("large.bin", b"123");
        dir.file("medium.bin", b"12");
        let options = Options {
            mode: GroupMode::Count,
            source: dir.path.clone(),
            recursive: false,
            suffix: "*".into(),
            per_group: 1,
            prefix: "size".into(),
            sort: SortKey::Size,
            descending: true,
        };
        let (summary, _) = capture(options);
        assert_eq!(summary.moved, 3);
        assert!(dir.path.join("size_1/large.bin").exists());
        assert!(dir.path.join("size_3/small.bin").exists());
    }

    #[test]
    fn groups_by_year_month_from_mtime() {
        let dir = TempDir::new("month");
        dir.file("a.txt", b"x");
        dir.file("b.txt", b"y");
        let stamp = UNIX_EPOCH + Duration::from_secs(1_780_000_000);
        let file = fs::OpenOptions::new()
            .write(true)
            .open(dir.path.join("a.txt"))
            .unwrap();
        file.set_modified(stamp).unwrap();
        drop(file);

        let options = Options {
            mode: GroupMode::YearMonth,
            source: dir.path.clone(),
            recursive: false,
            suffix: "*".into(),
            per_group: 1,
            prefix: "Group".into(),
            sort: SortKey::Name,
            descending: false,
        };
        let (summary, _) = capture(options);
        assert_eq!(summary.moved, 2);
        assert_eq!(summary.folders, 2);
    }
}
