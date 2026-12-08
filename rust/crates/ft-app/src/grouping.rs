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
    /// 已经位于目标分组文件夹里、无需移动（对整理过的目录再分一次时常见）
    pub in_place: usize,
    pub skipped: usize,
    pub failed: usize,
    pub folders: usize,
}

/// 逐条明细日志的上限：命中量很大时只列前若干条，避免刷屏并拖慢界面。
const DETAIL_LOG_LIMIT: usize = 20;

/// 判断两个路径是否指向同一个文件（Windows 路径大小写不敏感，正反斜杠等价）。
fn same_path(a: &Path, b: &Path) -> bool {
    fn normalize(path: &Path) -> String {
        path.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    }
    normalize(a) == normalize(b)
}

/// 扫描到的一个待分组文件。
#[derive(Clone, Debug)]
struct FileEntry {
    /// 相对源目录的路径（统一用 / 分隔），用于定位源文件、写日志
    rel: String,
    /// 纯文件名：移入分组文件夹时只保留文件名，不带原来的子目录层级
    name: String,
    /// 文件字节数，按大小排序时使用
    size: u64,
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

fn scope_desc(recursive: bool) -> &'static str {
    if recursive {
        "遍历所有子文件夹"
    } else {
        "仅根目录"
    }
}

fn flatten_note(recursive: bool, target: &str) -> Option<String> {
    if recursive {
        Some(format!(
            "子目录里的文件会直接移入{target}（平铺，不保留原来的文件夹层级）。"
        ))
    } else {
        None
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
) -> Result<Vec<FileEntry>, String> {
    let match_all = suffix.is_empty() || suffix == ALL_FILES;
    let suffix_lower = suffix.to_lowercase();
    let mut files = Vec::new();

    fn visit_dir(
        dir: &Path,
        source: &Path,
        recursive: bool,
        match_all: bool,
        suffix_lower: &str,
        files: &mut Vec<FileEntry>,
    ) {
        let Ok(read_dir) = fs::read_dir(dir) else { return };
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Ok(metadata) = fs::metadata(&path) else { continue };
            if metadata.is_dir() {
                if recursive {
                    visit_dir(&path, source, recursive, match_all, suffix_lower, files);
                }
                continue;
            }
            if !metadata.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if !match_all && !name.to_lowercase().ends_with(suffix_lower) {
                continue;
            }
            let rel = path
                .strip_prefix(source)
                .unwrap_or(Path::new(&name))
                .to_string_lossy()
                .replace('\\', "/");
            files.push(FileEntry {
                rel,
                name,
                size: metadata.len(),
            });
        }
    }

    visit_dir(source, source, recursive, match_all, &suffix_lower, &mut files);

    // 先按文件名、再按相对路径排序，保证同名文件来自不同子目录时顺序也固定。
    files.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.rel.cmp(&b.rel)));
    match sort {
        SortKey::Name => {
            if descending {
                files.reverse();
            }
        }
        SortKey::Size => {
            // 按大小升序；大小相同按文件名升序，结果可复现（与旧版一致）。
            files.sort_by(|a, b| {
                a.size
                    .cmp(&b.size)
                    .then_with(|| a.name.cmp(&b.name))
                    .then_with(|| a.rel.cmp(&b.rel))
            });
            if descending {
                // 体积降序；体积相同仍按文件名升序。
                files.sort_by(|a, b| {
                    b.size
                        .cmp(&a.size)
                        .then_with(|| a.name.cmp(&b.name))
                        .then_with(|| a.rel.cmp(&b.rel))
                });
            }
        }
    }
    Ok(files)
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
    if summary.in_place > 0 {
        message.push_str(&format!("已就位 {} 个。", summary.in_place));
    }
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
    if summary.in_place > 0 {
        text.push_str(&format!("，已就位 {} 个", summary.in_place));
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
            "共找到 {} 个文件（{}，{}），按{}排序后，每组 {} 个分为 {} 组（文件夹名前缀 {}_）...",
            files.len(),
            suffix_desc(&suffix),
            scope_desc(options.recursive),
            sort_desc(options.sort, options.descending),
            per_group,
            total_groups,
            prefix
        ),
        0,
    );
    if let Some(note) = flatten_note(options.recursive, "分组文件夹") {
        log(note, 0);
    }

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

    let mut skip_logs = 0usize;
    let mut fail_logs = 0usize;

    for group_index in 1..=total_groups {
        let group_dir = options.source.join(format!("{prefix}_{group_index}"));
        let start = (group_index - 1) * per_group;
        let end = (group_index * per_group).min(files.len());
        let chunk = &files[start..end];
        let existed = group_dir.is_dir();
        match fs::create_dir_all(&group_dir) {
            Ok(()) => {
                if !existed {
                    summary.folders += 1;
                }
            }
            Err(err) => {
                summary.failed += chunk.len();
                log(
                    format!("创建文件夹失败：{}（{err}）", group_dir.display()),
                    2,
                );
                continue;
            }
        }

        for entry in chunk {
            let source_path = options.source.join(&entry.rel);
            // 只取文件名：子目录里的文件也直接放进分组文件夹，不重建原来的层级
            let target_path = group_dir.join(&entry.name);
            // 文件本来就在这个分组文件夹里（对整理过的目录再分一次时很常见）：
            // 不是同名冲突，直接算“已就位”，既不移动也不报错。
            if same_path(&source_path, &target_path) {
                summary.in_place += 1;
                continue;
            }
            if fsops::path_exists(&target_path) {
                summary.skipped += 1;
                if skip_logs < DETAIL_LOG_LIMIT {
                    skip_logs += 1;
                    log(
                        format!(
                            "  跳过（分组文件夹内已存在同名文件，防止覆盖）：{}",
                            entry.rel
                        ),
                        2,
                    );
                }
                continue;
            }
            match fs::rename(&source_path, &target_path) {
                Ok(()) => summary.moved += 1,
                Err(err) => {
                    summary.failed += 1;
                    if fail_logs < DETAIL_LOG_LIMIT {
                        fail_logs += 1;
                        log(format!("  移动失败：{} -> {err}", entry.rel), 2);
                    }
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

    if summary.in_place > 0 {
        log(
            format!(
                "  已有 {} 个文件就在目标文件夹里，保持原位（对整理过的目录再分一次时属正常）。",
                summary.in_place
            ),
            0,
        );
    }
    if summary.skipped > DETAIL_LOG_LIMIT {
        log(
            format!(
                "  另有 {} 个同名跳过未逐条列出（合计 {} 个）。",
                summary.skipped - DETAIL_LOG_LIMIT,
                summary.skipped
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
            "共找到 {} 个文件（{}，{}），按修改时间归入 年-月 文件夹...",
            files.len(),
            suffix_desc(&suffix),
            scope_desc(options.recursive)
        ),
        0,
    );
    if let Some(note) = flatten_note(options.recursive, "月份文件夹") {
        log(note, 0);
    }

    let mut summary = Summary {
        files: files.len(),
        ..Summary::default()
    };
    let mut folders = HashSet::new();
    let mut skip_logs = 0usize;
    let mut fail_logs = 0usize;

    for entry in &files {
        let source_path = options.source.join(&entry.rel);
        let modified = match fs::metadata(&source_path).and_then(|meta| meta.modified()) {
            Ok(time) => time,
            Err(err) => {
                summary.failed += 1;
                if fail_logs < DETAIL_LOG_LIMIT {
                    fail_logs += 1;
                    log(format!("  读取修改时间失败：{} -> {err}", entry.rel), 2);
                }
                continue;
            }
        };
        let folder_name = format_year_month(modified);
        let folder_path = options.source.join(&folder_name);

        // 文件已经在这个月份文件夹里：算“已就位”，不移动也不报错。
        if let Some(parent) = source_path.parent() {
            if same_path(parent, &folder_path) {
                summary.in_place += 1;
                continue;
            }
        }

        if !folders.contains(&folder_name) {
            if fsops::path_exists(&folder_path) && !folder_path.is_dir() {
                summary.failed += 1;
                if fail_logs < DETAIL_LOG_LIMIT {
                    fail_logs += 1;
                    log(
                        format!(
                            "目标路径已被同名文件占用，跳过：{} -> {folder_name}",
                            entry.rel
                        ),
                        2,
                    );
                }
                continue;
            }
            let existed = folder_path.is_dir();
            match fs::create_dir_all(&folder_path) {
                Ok(()) => {
                    folders.insert(folder_name.clone());
                    if !existed {
                        summary.folders += 1;
                        log(format!("  已创建文件夹：{folder_name}"), 0);
                    }
                }
                Err(err) => {
                    summary.failed += 1;
                    log(format!("  创建文件夹失败：{folder_name}（{err}）"), 2);
                    continue;
                }
            }
        }

        // 只取文件名：子目录里的文件也直接放进月份文件夹，不重建原来的层级
        let target_path = folder_path.join(&entry.name);
        if fsops::path_exists(&target_path) {
            summary.skipped += 1;
            if skip_logs < DETAIL_LOG_LIMIT {
                skip_logs += 1;
                log(
                    format!(
                        "  跳过（{folder_name} 内已存在同名文件，防止覆盖）：{}",
                        entry.rel
                    ),
                    2,
                );
            }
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
                if fail_logs < DETAIL_LOG_LIMIT {
                    fail_logs += 1;
                    log(format!("  移动失败：{} -> {err}", entry.rel), 2);
                }
            }
        }
    }

    if summary.in_place > 0 {
        log(
            format!(
                "  已有 {} 个文件就在对应月份文件夹里，保持原位。",
                summary.in_place
            ),
            0,
        );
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

        /// 在子目录里建文件（相对路径用 / 分隔），用于递归相关用例
        fn sub_file(&self, rel: &str, bytes: &[u8]) {
            let path = self.path.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut file = fs::File::create(path).unwrap();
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

    #[test]
    fn recursive_grouping_flattens_subfolders_into_group_folder() {
        let dir = TempDir::new("recursive-flat");
        dir.file("root.jpg", b"1");
        dir.sub_file("sub/a.jpg", b"2");
        dir.sub_file("sub/deep/b.jpg", b"3");
        let options = Options {
            mode: GroupMode::Count,
            source: dir.path.clone(),
            recursive: true,
            suffix: ".jpg".into(),
            per_group: 10,
            prefix: "flat".into(),
            sort: SortKey::Name,
            descending: false,
        };
        let (summary, messages) = capture(options);
        assert_eq!(summary.files, 3);
        assert_eq!(summary.moved, 3);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.folders, 1);
        // 文件直接落在分组文件夹里，不重建 sub / deep 层级
        assert!(dir.path.join("flat_1/root.jpg").exists());
        assert!(dir.path.join("flat_1/a.jpg").exists());
        assert!(dir.path.join("flat_1/b.jpg").exists());
        assert!(!dir.path.join("flat_1/sub").exists());
        assert!(messages.iter().any(|line| line.contains("遍历所有子文件夹")));
        assert!(messages.iter().any(|line| line.contains("不保留原来的文件夹层级")));
    }

    #[test]
    fn recursive_grouping_skips_same_name_from_other_subfolder() {
        let dir = TempDir::new("recursive-dup");
        dir.sub_file("a/dup.jpg", b"a");
        dir.sub_file("b/dup.jpg", b"b");
        let options = Options {
            mode: GroupMode::Count,
            source: dir.path.clone(),
            recursive: true,
            suffix: ".jpg".into(),
            per_group: 10,
            prefix: "g".into(),
            sort: SortKey::Name,
            descending: false,
        };
        let (summary, messages) = capture(options);
        assert_eq!(summary.files, 2);
        assert_eq!(summary.moved, 1);
        assert_eq!(summary.skipped, 1);
        // a/dup.jpg 先按相对路径排到前面并移入分组文件夹，b/dup.jpg 同名跳过、留在原处
        assert_eq!(
            fs::read_to_string(dir.path.join("g_1/dup.jpg")).unwrap(),
            "a"
        );
        assert_eq!(fs::read_to_string(dir.path.join("b/dup.jpg")).unwrap(), "b");
        assert!(messages
            .iter()
            .any(|line| line.contains("跳过") && line.contains("b/dup.jpg")));
    }

    #[test]
    fn recursive_year_month_flattens_into_month_folder() {
        let dir = TempDir::new("recursive-month");
        dir.sub_file("sub/a.txt", b"x");
        let stamp = UNIX_EPOCH + Duration::from_secs(1_780_000_000);
        let file = fs::OpenOptions::new()
            .write(true)
            .open(dir.path.join("sub/a.txt"))
            .unwrap();
        file.set_modified(stamp).unwrap();
        drop(file);
        let folder = format_year_month(stamp);

        let options = Options {
            mode: GroupMode::YearMonth,
            source: dir.path.clone(),
            recursive: true,
            suffix: "*".into(),
            per_group: 1,
            prefix: "Group".into(),
            sort: SortKey::Name,
            descending: false,
        };
        let (summary, _) = capture(options);
        assert_eq!(summary.moved, 1);
        assert_eq!(summary.folders, 1);
        assert!(dir.path.join(&folder).join("a.txt").exists());
        assert!(!dir.path.join(&folder).join("sub").exists());
    }

    /// 对已经分过组的目录再分一次：文件本来就在目标文件夹里，应当算“已就位”，
    /// 不能报同名冲突，也不能移动（旧实现会逐条打“跳过”，海量文件时把界面拖死）。
    #[test]
    fn regrouping_already_grouped_tree_keeps_files_in_place() {
        let dir = TempDir::new("regroup");
        dir.sub_file("mp4_1/a.mp4", b"a");
        dir.sub_file("mp4_1/b.mp4", b"b");
        dir.sub_file("mp4_2/c.mp4", b"c");
        let options = Options {
            mode: GroupMode::Count,
            source: dir.path.clone(),
            recursive: true,
            suffix: ".mp4".into(),
            per_group: 2,
            prefix: "mp4".into(),
            sort: SortKey::Name,
            descending: false,
        };
        let (summary, messages) = capture(options);
        assert_eq!(summary.files, 3);
        assert_eq!(summary.moved, 0);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.in_place, 3);
        assert_eq!(summary.folders, 0);
        assert!(dir.path.join("mp4_1/a.mp4").exists());
        assert!(dir.path.join("mp4_2/c.mp4").exists());
        assert!(!messages.iter().any(|line| line.contains("跳过（")));
        assert!(messages.iter().any(|line| line.contains("保持原位")));
    }

    /// 明细日志设上限：大量同名跳过时只列前 20 条，其余汇总一行。
    #[test]
    fn detail_logs_are_capped_for_many_skips() {
        let dir = TempDir::new("logcap");
        for index in 0..30 {
            dir.sub_file(&format!("sub{index:02}/dup.jpg"), b"x");
        }
        let options = Options {
            mode: GroupMode::Count,
            source: dir.path.clone(),
            recursive: true,
            suffix: ".jpg".into(),
            per_group: 30,
            prefix: "g".into(),
            sort: SortKey::Name,
            descending: false,
        };
        let (summary, messages) = capture(options);
        assert_eq!(summary.moved, 1);
        assert_eq!(summary.skipped, 29);
        let detail = messages.iter().filter(|line| line.contains("跳过（")).count();
        assert_eq!(detail, DETAIL_LOG_LIMIT);
        assert!(messages.iter().any(|line| line.contains("未逐条列出")));
    }
}
