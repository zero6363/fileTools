use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    time::Instant,
};

use chrono::{Datelike, Duration, Local, NaiveDate, NaiveDateTime, TimeZone};

const SDK_DLL: &[u8] =
    include_bytes!("../../../../bin/Everything-SDK/dll/Everything3_x64.dll");
/// 默认抓取体积最大的 10 万个文件；截断后可手动扩展。
pub const DEFAULT_LIMIT: usize = 100_000;
/// 截断后第一次手动扩展的上限；仍不够时可继续扩展为全部。
pub const EXPANDED_LIMIT: usize = 300_000;
/// 页面文件夹排行只展示前 50 条；数据层仍保留完整分组供 CLI / 导出使用。
pub const FOLDER_ROW_LIMIT: usize = 50;
/// 归档文件面板展示体积最大的前 20 个。
pub const ARCHIVE_TOP_LIMIT: usize = 20;
const PAGE_SIZE: usize = 5_000;

/// 常见压缩 / 归档扩展名，统一按小写匹配。
pub const ARCHIVE_EXTENSIONS: &[&str] = &[
    "zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "tbz2", "xz", "txz", "zst", "cab", "lz",
    "lzma", "br", "ace", "arj",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeField {
    Created,
    Modified,
}

impl TimeField {
    pub fn label(self) -> &'static str {
        match self {
            Self::Created => "创建",
            Self::Modified => "修改",
        }
    }
}

/// 文件夹排行的分组方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupMode {
    /// 相对搜索范围的第一层文件夹。
    TopFolder,
    /// 文件实际所在的父文件夹。
    ParentFolder,
}

impl GroupMode {
    pub fn from_index(index: i32) -> Self {
        if index == 1 {
            Self::ParentFolder
        } else {
            Self::TopFolder
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateRange {
    /// 精确到分钟，Everything 使用 `dc:` / `dm:` 的 ISO 8601 写法。
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeRange {
    /// 0 表示不限下限。
    pub min_mb: u64,
    /// 0 表示不限上限。
    pub max_mb: u64,
}

#[derive(Clone, Debug)]
pub struct ChangeQuery {
    /// 搜索范围。可以是本机 / UNC 路径，也可以直接写 Everything 高级语法。
    pub scope: String,
    pub created: Option<DateRange>,
    pub modified: Option<DateRange>,
    /// 只保留最后修改时间早于该时刻的文件；用于“未修改超过 N 天”筛选。
    pub stale_before: Option<NaiveDateTime>,
    pub size: Option<SizeRange>,
    /// 勾选后按路径前缀递归；不勾选用 `parent:` 只查当前目录。
    pub include_subdirs: bool,
    /// 文件夹排行按一级文件夹还是按所在文件夹汇总。
    pub group_mode: GroupMode,
    pub limit: usize,
}

/// 判断输入是不是一个纯路径（而不是 Everything 表达式）。
/// 纯路径会按“包含子目录”开关转换成 `"路径\"` 或 `parent:"路径"`。
/// 未加引号的空格分隔输入不再算路径：第一个词当范围，其余词当关键词，
/// 交给 Everything 按空格做 AND（与 Everything 本体一致）。
pub fn is_path_scope(input: &str) -> bool {
    let text = input.trim();
    if text.is_empty() {
        return false;
    }

    if let Some(rest) = text.strip_prefix('"') {
        // `"路径"` 允许带空格；`"路径" 关键词` 这种带尾巴的是表达式，不是单一路径。
        let Some(end) = rest.find('"') else {
            return false;
        };
        if !rest[end + 1..].trim().is_empty() {
            return false;
        }
        return is_plain_path(&rest[..end]);
    }

    if text.split_whitespace().count() > 1 {
        return false;
    }
    is_plain_path(text)
}

/// 单个词是否看起来像一个绝对路径（盘符或 UNC），且没有通配符、没有第二个冒号。
fn is_plain_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    let absolute = (text.len() >= 3
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || text.starts_with("\\\\");
    if !absolute {
        return false;
    }

    // 盘符后只允许一个冒号；`D:\foo ext:jpg` 这类带过滤条件的按高级语法处理。
    if text.chars().filter(|c| *c == ':').count() > 1 {
        return false;
    }

    !text.contains('*') && !text.contains('?')
}

/// 取路径词的标准形式（去引号、去尾部斜杠）；不是路径词返回 None。
fn path_base(token: &str) -> Option<String> {
    if !is_path_scope(token) {
        return None;
    }
    let path = token.trim_matches('"').trim();
    let base = path.trim_end_matches(['\\', '/']);
    let base = if base.is_empty() { path } else { base };
    Some(base.replace('"', ""))
}

/// 把单个词转成 Everything 片段。
/// 包含子目录时只补一个结尾反斜杠，靠正文匹配截住同名兄弟目录（`D:\Photos` 不会吃到 `D:\Photos2`）；
/// 不同路径拼出同一串的概率可忽略，所以不整段加引号，路径里的空格照常按关键词分隔。
/// 只看当前目录时用 `parent:` 精确限定父目录，那里是值语法，必须加引号。
fn path_term(token: &str, include_subdirs: bool) -> String {
    match path_base(token) {
        None => token.to_string(),
        Some(base) => {
            if include_subdirs {
                format!("{base}\\")
            } else {
                format!("parent:\"{base}\"")
            }
        }
    }
}

/// 用户自己写了引号时保留引号，整体当短语，不再拆词。
fn quoted_path_term(token: &str, include_subdirs: bool) -> String {
    match path_base(token) {
        None => token.to_string(),
        Some(base) => {
            if include_subdirs {
                format!("\"{}\"", format!("{base}\\"))
            } else {
                format!("parent:\"{base}\"")
            }
        }
    }
}

/// 把搜索范围转成 Everything 片段。
/// - 纯路径：按子目录开关处理；
/// - `"含 空格 的 路径" 关键词`：引号里是路径，后面按关键词；
/// - `D:\摄影 街拍 夜景`：第一个词当范围，其余词原样保留，由 Everything 做 AND。
pub fn scope_search_text(scope: &str, include_subdirs: bool) -> Option<String> {
    let trimmed = scope.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            let inner = &rest[..end];
            if is_plain_path(inner) {
                let close = end + 1;
                let head = quoted_path_term(&trimmed[..=close], include_subdirs);
                let tail = trimmed[close + 1..].trim();
                if tail.is_empty() {
                    return Some(head);
                }
                return Some(format!("{head} {tail}"));
            }
        }
        // 引号里不是路径：整段照原样交给 Everything（短语 + 关键词）。
        return Some(trimmed.to_string());
    }

    let mut tokens = trimmed.split_whitespace();
    let first = tokens.next().unwrap_or("");
    let tail: Vec<&str> = tokens.collect();
    if tail.is_empty() {
        return Some(path_term(trimmed, include_subdirs));
    }
    if include_subdirs {
        // 多个词就是多个 AND 条件，原样交给 Everything。路径里的空格也一样按词拆开：
        // 这段文字出现在同一批文件路径里的概率极高，不必赌哪几个词属于路径。
        return Some(trimmed.to_string());
    }
    if !is_path_scope(first) {
        // 全是关键词：原样交给 Everything，空格即 AND。
        return Some(trimmed.to_string());
    }
    Some(format!(
        "{} {}",
        path_term(first, false),
        tail.join(" ")
    ))
}

impl ChangeQuery {
    /// 生成 Everything 搜索表达式。日期范围用 `..`，支持精确到分钟；
    /// `size:` 在 Everything 内部过滤，避免先全量拉回本地再筛。
    pub fn search_text(&self) -> String {
        let mut parts = Vec::new();

        if let Some(scope) = scope_search_text(&self.scope, self.include_subdirs) {
            parts.push(scope);
        }

        if let Some(range) = self.created {
            parts.push(format!(
                "dc:{}..{}",
                range.start.format("%Y-%m-%dT%H:%M"),
                range.end.format("%Y-%m-%dT%H:%M")
            ));
        }
        if let Some(range) = self.modified {
            parts.push(format!(
                "dm:{}..{}",
                range.start.format("%Y-%m-%dT%H:%M"),
                range.end.format("%Y-%m-%dT%H:%M")
            ));
        }
        if let Some(stale_before) = self.stale_before {
            parts.push(format!(
                "dm:<{}",
                stale_before.format("%Y-%m-%dT%H:%M")
            ));
        }
        if let Some(size) = self.size {
            match (size.min_mb, size.max_mb) {
                (0, 0) => {}
                (min, 0) => parts.push(format!("size:>={min}mb")),
                (0, max) => parts.push(format!("size:<={max}mb")),
                (min, max) => parts.push(format!("size:{min}mb..{max}mb")),
            }
        }
        parts.push("file:".to_string());

        parts.join(" ")
    }

    /// 时间分布用哪个时间口径：勾了修改时间优先按修改，否则按创建。
    pub fn chart_time_field(&self) -> TimeField {
        if self.modified.is_some() {
            TimeField::Modified
        } else {
            TimeField::Created
        }
    }

    /// 时间分布范围：优先用勾选的时间范围；都没勾时按结果里的实际日期跨度。
    pub fn chart_range(&self, files: &[ChangeFile]) -> Option<(NaiveDate, NaiveDate)> {
        if let Some(range) = self.modified {
            return Some((range.start.date(), range.end.date()));
        }
        if let Some(range) = self.created {
            return Some((range.start.date(), range.end.date()));
        }

        let field = self.chart_time_field();
        let mut min = None;
        let mut max = None;
        for file in files {
            let ts = match field {
                TimeField::Created => file.created,
                TimeField::Modified => file.modified,
            };
            let Some(date) = ts.and_then(|value| Local.timestamp_opt(value, 0).single()) else {
                continue;
            };
            let date = date.date_naive();
            min = Some(min.map_or(date, |current: NaiveDate| current.min(date)));
            max = Some(max.map_or(date, |current: NaiveDate| current.max(date)));
        }
        Some((min?, max?))
    }
}

#[derive(Clone, Debug)]
pub struct ChangeFile {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub created: Option<i64>,
    pub modified: Option<i64>,
    pub folder: String,
    pub extension: String,
}

/// 无上限枚举一个搜索范围的汇总；查重页用它流式读取文件，避免一次性建大 Vec。
#[derive(Clone, Debug, Default)]
pub struct FileEnumSummary {
    pub total: u64,
    pub emitted: u64,
    pub cancelled: bool,
}

#[derive(Clone, Debug)]
pub struct FolderGrowth {
    pub folder: String,
    /// 文件夹真实路径，供 UI 右键打开。
    pub path: String,
    pub count: usize,
    pub size: u64,
    pub count_share: f64,
    pub size_share: f64,
}

#[derive(Clone, Debug)]
pub struct ArchiveFile {
    pub name: String,
    pub folder: String,
    pub size: u64,
}

#[derive(Clone, Debug, Default)]
pub struct ArchiveSummary {
    pub count: usize,
    pub size: u64,
    pub count_share: f64,
    pub size_share: f64,
    pub files: Vec<ArchiveFile>,
}

#[derive(Clone, Debug)]
pub struct TypeGrowth {
    pub extension: String,
    pub count: usize,
    pub size: u64,
    pub count_share: f64,
    pub size_share: f64,
}

#[derive(Clone, Debug)]
pub struct TimeBar {
    pub label: String,
    pub count: usize,
    pub size: u64,
    pub height: f32,
}

#[derive(Clone, Debug)]
pub struct ChangeReport {
    pub query_text: String,
    pub start: String,
    pub end: String,
    pub time_field: String,
    pub total: u64,
    pub scanned: u64,
    pub truncated: bool,
    pub total_size: u64,
    pub avg_size: u64,
    pub folders: Vec<FolderGrowth>,
    pub archives: ArchiveSummary,
    pub types: Vec<TypeGrowth>,
    pub time_bars: Vec<TimeBar>,
    pub time_title: String,
    pub top_by_count: Option<FolderGrowth>,
    pub top_by_size: Option<FolderGrowth>,
    pub files: Vec<ChangeFile>,
    pub elapsed_ms: u128,
}

impl ChangeReport {
    pub fn write_csv(&self, path: &Path) -> Result<(), String> {
        let mut out = String::from("\u{feff}");
        out.push_str("文件名,路径,大小(字节),创建时间,修改时间,分组文件夹,类型\n");
        for file in &self.files {
            let row = [
                csv_escape(&file.name),
                csv_escape(&file.path),
                file.size.to_string(),
                csv_escape(&format_ts(file.created)),
                csv_escape(&format_ts(file.modified)),
                csv_escape(&file.folder),
                csv_escape(&file.extension),
            ];
            out.push_str(&row.join(","));
            out.push('\n');
        }
        fs::write(path, out).map_err(|error| format!("写入 CSV 失败：{error}"))
    }
}

/// 快捷预设：开始取当天 00:00，结束取当天 23:59，保证分钟级范围包含整天。
pub fn preset_range(index: i32) -> Result<(NaiveDateTime, NaiveDateTime), String> {
    let today = Local::now().date_naive();
    let start_of = |date: NaiveDate| {
        date.and_hms_opt(0, 0, 0)
            .expect("00:00:00 is always a valid time")
    };
    let end_of = |date: NaiveDate| {
        date.and_hms_opt(23, 59, 0)
            .expect("23:59:00 is always a valid time")
    };
    match index {
        0 => Ok((start_of(today), end_of(today))),
        1 => Ok((start_of(today - Duration::days(6)), end_of(today))),
        2 => Ok((start_of(today - Duration::days(29)), end_of(today))),
        _ => Err("自定义范围请直接选择开始和结束时间".to_string()),
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let value = bytes as f64;
    if value >= TIB {
        format!("{:.2} TB", value / TIB)
    } else if value >= GIB {
        format!("{:.2} GB", value / GIB)
    } else if value >= MIB {
        format!("{:.1} MB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_percent(share: f64) -> String {
    let percent = share * 100.0;
    if percent > 0.0 && percent < 1.0 {
        "<1%".to_string()
    } else {
        format!("{:.0}%", percent)
    }
}

/// 时间柱状图顶部的紧凑体积标签，避免小时/天较多时互相压字。
pub fn format_bytes_compact(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let value = bytes as f64;
    if value >= TIB {
        format!("{:.1}T", value / TIB)
    } else if value >= GIB {
        if value >= 10.0 * GIB {
            format!("{:.0}G", value / GIB)
        } else {
            format!("{:.1}G", value / GIB)
        }
    } else if value >= MIB {
        if value >= 10.0 * MIB {
            format!("{:.0}M", value / MIB)
        } else {
            format!("{:.1}M", value / MIB)
        }
    } else if value >= KIB {
        format!("{:.0}K", value / KIB)
    } else {
        format!("{bytes}B")
    }
}

pub fn format_ts(ts: Option<i64>) -> String {
    ts.and_then(|value| Local.timestamp_opt(value, 0).single())
        .map(|date| date.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

pub fn filetime_to_unix(filetime: u64) -> Option<i64> {
    if filetime == 0 || filetime == u64::MAX {
        return None;
    }
    let seconds = i64::try_from(filetime / 10_000_000).ok()?;
    seconds.checked_sub(11_644_473_600)
}

/// 从搜索范围里提取路径：支持纯路径，也支持 `"路径\" ext:jpg` 这类高级表达式。
fn scope_base_path(scope: &str) -> Option<String> {
    let text = scope.trim();
    if text.starts_with('"') {
        let rest = &text[1..];
        if let Some(end) = rest.find('"') {
            let candidate = rest[..end].trim();
            if is_path_scope(candidate) {
                return Some(candidate.to_string());
            }
        }
    }
    let first = text.split_whitespace().next()?;
    if is_path_scope(first) {
        return Some(first.to_string());
    }
    None
}

pub fn group_folder(full_path: &str, root: &str) -> String {
    let root = root.trim();
    let root = if is_path_scope(root) {
        Some(root.to_string())
    } else {
        scope_base_path(root)
    };

    if let Some(root) = root {
        let root = root
            .trim_matches('"')
            .trim()
            .trim_end_matches(['\\', '/']);
        if !root.is_empty() {
            if let Some(rest) = strip_prefix_ci(full_path, root) {
                let rest = rest.trim_start_matches(['\\', '/']);
                if rest.is_empty() {
                    return "(根目录)".to_string();
                }
                if rest.contains('\\') || rest.contains('/') {
                    return rest
                        .split(|c| c == '\\' || c == '/')
                        .next()
                        .filter(|value| !value.is_empty())
                        .unwrap_or("(根目录)")
                        .to_string();
                }
                return "(根目录)".to_string();
            }
        }
    }

    absolute_top_folder(full_path)
}

/// 按文件实际所在的父文件夹分组。搜索范围内的路径显示相对目录；
/// 范围外的路径保留完整父目录，避免把不同盘的同名目录混在一起。
pub fn group_parent_folder(full_path: &str, root: &str) -> String {
    let path = full_path.replace('/', "\\");
    let root = root.trim();
    let root = if is_path_scope(root) {
        Some(root.to_string())
    } else {
        scope_base_path(root)
    };

    if let Some(root) = root {
        let root = root
            .trim_matches('"')
            .trim()
            .trim_end_matches(['\\', '/']);
        if !root.is_empty() {
            if let Some(rest) = strip_prefix_ci(&path, root) {
                let rest = rest.trim_start_matches(['\\', '/']);
                if rest.is_empty() {
                    return "(根目录)".to_string();
                }
                return match rest.rsplit_once('\\') {
                    Some((parent, _)) if !parent.is_empty() => parent.to_string(),
                    _ => "(根目录)".to_string(),
                };
            }
        }
    }

    match path.rsplit_once('\\') {
        Some((parent, _)) if !parent.is_empty() => parent.to_string(),
        _ => "(根目录)".to_string(),
    }
}

/// 常见归档 / 压缩文件判断，大小写不敏感。
pub fn is_archive_file(name: &str) -> bool {
    let extension = extension_of(name).to_ascii_lowercase();
    ARCHIVE_EXTENSIONS.contains(&extension.as_str())
}

fn scoped_root_text(root: &str) -> Option<String> {
    let root = root.trim();
    let root = if is_path_scope(root) {
        Some(root.to_string())
    } else {
        scope_base_path(root)
    };
    root.map(|value| {
        value
            .trim_matches('"')
            .trim()
            .trim_end_matches(['\\', '/'])
            .to_string()
    })
    .filter(|value| !value.is_empty())
}

fn parent_folder_path(full_path: &str) -> String {
    let path = full_path.replace('/', "\\");
    match path.rsplit_once('\\') {
        Some((parent, _)) if !parent.is_empty() => parent.to_string(),
        _ => "(根目录)".to_string(),
    }
}

/// 把分组显示名还原成真实文件夹路径：
/// 绝对路径 / UNC 直接使用，相对目录拼回搜索根，`(根目录)` 回到根目录。
fn grouped_folder_path(label: &str, full_path: &str, root: &str) -> String {
    if label == "(根目录)" {
        return scoped_root_text(root).unwrap_or_else(|| parent_folder_path(full_path));
    }
    if label.starts_with("\\\\") || label.contains(':') {
        return label.to_string();
    }
    if let Some(root) = scoped_root_text(root) {
        return format!(
            "{}\\{}",
            root.trim_end_matches(['\\', '/']),
            label.trim_start_matches(['\\', '/'])
        );
    }
    parent_folder_path(full_path)
}

/// 搜索范围为空（全部索引）时，按“盘符 / 共享根下的第一层目录”分组。
fn absolute_top_folder(full_path: &str) -> String {
    let path = full_path.replace('/', "\\");
    if let Some(rest) = path.strip_prefix("\\\\") {
        let parts: Vec<&str> = rest.split('\\').filter(|part| !part.is_empty()).collect();
        return match parts.as_slice() {
            [server, share, first, ..] if parts.len() >= 4 => {
                format!("\\\\{server}\\{share}\\{first}")
            }
            [server, share, ..] => format!("\\\\{server}\\{share}"),
            _ => "(根目录)".to_string(),
        };
    }

    if path.len() >= 3 && path.as_bytes()[1] == b':' && path.as_bytes()[2] == b'\\' {
        let drive = &path[..2];
        let rest = &path[3..];
        if rest.contains('\\') {
            if let Some(first) = rest.split('\\').find(|part| !part.is_empty()) {
                return format!("{drive}\\{first}");
            }
        }
        return format!("{drive}\\");
    }

    path.rsplit_once('\\')
        .map(|(dir, _)| dir)
        .filter(|dir| !dir.is_empty())
        .unwrap_or("(根目录)")
        .to_string()
}

fn strip_prefix_ci<'a>(full: &'a str, root: &str) -> Option<&'a str> {
    if full.len() < root.len() {
        return None;
    }
    let head = full.get(..root.len())?;
    if !head.eq_ignore_ascii_case(root) {
        return None;
    }
    let rest = &full[root.len()..];
    if rest.is_empty() {
        Some("")
    } else if rest.starts_with('\\') || rest.starts_with('/') {
        Some(rest)
    } else {
        None
    }
}

fn join_path(path: &str, name: &str) -> String {
    if path.is_empty() {
        return name.to_string();
    }
    let trimmed = path.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        format!("\\{name}")
    } else {
        format!("{trimmed}\\{name}")
    }
}

fn extension_of(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() => ext.to_ascii_uppercase(),
        _ => "(无扩展名)".to_string(),
    }
}

fn csv_escape(value: &str) -> String {
    if value
        .chars()
        .any(|c| c == ',' || c == '"' || c == '\n' || c == '\r')
    {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TimeBucket {
    Hour,
    Day,
    Month,
    Year,
}

fn build_time_bars(
    files: &[ChangeFile],
    field: TimeField,
    range: Option<(NaiveDate, NaiveDate)>,
) -> (Vec<TimeBar>, String) {
    let Some((start, end)) = range else {
        return (Vec::new(), format!("按{}时间", field.label()));
    };
    if end < start {
        return (Vec::new(), format!("按{}时间", field.label()));
    }

    let span_days = (end - start).num_days() + 1;
    let bucket = if span_days <= 1 {
        TimeBucket::Hour
    } else if span_days <= 62 {
        TimeBucket::Day
    } else if span_days <= 1095 {
        TimeBucket::Month
    } else {
        TimeBucket::Year
    };

    let mut buckets: HashMap<String, (usize, u64)> = HashMap::new();
    for file in files {
        let ts = match field {
            TimeField::Created => file.created,
            TimeField::Modified => file.modified,
        };
        let Some(date) = ts.and_then(|value| Local.timestamp_opt(value, 0).single()) else {
            continue;
        };
        let key = match bucket {
            TimeBucket::Hour => date.format("%H:00").to_string(),
            TimeBucket::Day => date.format("%m-%d").to_string(),
            TimeBucket::Month => date.format("%Y-%m").to_string(),
            TimeBucket::Year => date.format("%Y").to_string(),
        };
        let entry = buckets.entry(key).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += file.size;
    }

    let mut bars = Vec::new();
    let mut push = |key: String| {
        let (count, size) = buckets.get(&key).copied().unwrap_or((0, 0));
        if count > 0 {
            bars.push(TimeBar {
                label: key,
                count,
                size,
                height: 0.0,
            });
        }
    };

    match bucket {
        TimeBucket::Hour => {
            for hour in 0..24 {
                push(format!("{hour:02}:00"));
            }
        }
        TimeBucket::Day => {
            let mut day = start;
            while day <= end {
                push(day.format("%m-%d").to_string());
                day += Duration::days(1);
            }
        }
        TimeBucket::Month => {
            let mut year = start.year();
            let mut month = start.month();
            loop {
                push(format!("{year:04}-{month:02}"));
                if year == end.year() && month == end.month() {
                    break;
                }
                month += 1;
                if month > 12 {
                    month = 1;
                    year += 1;
                }
                if year > end.year() {
                    break;
                }
            }
        }
        TimeBucket::Year => {
            for year in start.year()..=end.year() {
                push(format!("{year:04}"));
            }
        }
    }

    let max_size = bars.iter().map(|bar| bar.size).max().unwrap_or(0);
    for bar in &mut bars {
        bar.height = if max_size > 0 {
            bar.size as f32 / max_size as f32
        } else {
            0.0
        };
    }

    let title = match bucket {
        TimeBucket::Hour => format!("按{}小时", field.label()),
        TimeBucket::Day => format!("按{}天", field.label()),
        TimeBucket::Month => format!("按{}月", field.label()),
        TimeBucket::Year => format!("按{}年", field.label()),
    };
    (bars, title)
}

fn build_report(
    query: &ChangeQuery,
    query_text: String,
    total: u64,
    hit_limit: bool,
    files: Vec<ChangeFile>,
    elapsed_ms: u128,
) -> ChangeReport {
    let total_size = files.iter().map(|file| file.size).sum::<u64>();
    let scanned = files.len() as u64;
    // 分页期间索引可能继续变化，首屏总数可能小于最终抓到的唯一文件数。
    let total = total.max(scanned);
    let avg_size = if scanned > 0 { total_size / scanned } else { 0 };

    let mut folder_map: HashMap<String, FolderGrowth> = HashMap::new();
    let mut type_map: HashMap<String, TypeGrowth> = HashMap::new();
    for file in &files {
        let folder_name = match query.group_mode {
            GroupMode::TopFolder => file.folder.clone(),
            GroupMode::ParentFolder => group_parent_folder(&file.path, &query.scope),
        };
        let folder_path = grouped_folder_path(&folder_name, &file.path, &query.scope);
        let folder = folder_map
            .entry(folder_name.clone())
            .or_insert_with(|| FolderGrowth {
                folder: folder_name,
                path: folder_path,
                count: 0,
                size: 0,
                count_share: 0.0,
                size_share: 0.0,
            });
        folder.count += 1;
        folder.size += file.size;

        let file_type = type_map
            .entry(file.extension.clone())
            .or_insert_with(|| TypeGrowth {
                extension: file.extension.clone(),
                count: 0,
                size: 0,
                count_share: 0.0,
                size_share: 0.0,
            });
        file_type.count += 1;
        file_type.size += file.size;
    }

    let mut folders: Vec<FolderGrowth> = folder_map.into_values().collect();
    folders.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| b.count.cmp(&a.count)));
    for folder in &mut folders {
        folder.count_share = if scanned > 0 {
            folder.count as f64 / scanned as f64
        } else {
            0.0
        };
        folder.size_share = if total_size > 0 {
            folder.size as f64 / total_size as f64
        } else {
            0.0
        };
    }

    let mut types: Vec<TypeGrowth> = type_map.into_values().collect();
    types.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| b.count.cmp(&a.count)));
    for file_type in &mut types {
        file_type.count_share = if scanned > 0 {
            file_type.count as f64 / scanned as f64
        } else {
            0.0
        };
        file_type.size_share = if total_size > 0 {
            file_type.size as f64 / total_size as f64
        } else {
            0.0
        };
    }

    let mut archive_files: Vec<&ChangeFile> = files
        .iter()
        .filter(|file| is_archive_file(&file.name))
        .collect();
    archive_files.sort_by(|a, b| {
        b.size
            .cmp(&a.size)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    let archive_count = archive_files.len();
    let archive_size = archive_files.iter().map(|file| file.size).sum::<u64>();
    let archives = ArchiveSummary {
        count: archive_count,
        size: archive_size,
        count_share: if scanned > 0 {
            archive_count as f64 / scanned as f64
        } else {
            0.0
        },
        size_share: if total_size > 0 {
            archive_size as f64 / total_size as f64
        } else {
            0.0
        },
        files: archive_files
            .iter()
            .take(ARCHIVE_TOP_LIMIT)
            .map(|file| ArchiveFile {
                name: file.name.clone(),
                folder: group_parent_folder(&file.path, &query.scope),
                size: file.size,
            })
            .collect(),
    };

    let top_by_count = folders.iter().max_by_key(|folder| folder.count).cloned();
    let top_by_size = folders.iter().max_by_key(|folder| folder.size).cloned();
    let chart_field = query.chart_time_field();
    let chart_range = query.chart_range(&files);
    let (time_bars, time_title) = build_time_bars(&files, chart_field, chart_range);

    let mut files = files;
    files.sort_by(|a, b| a.path.to_lowercase().cmp(&b.path.to_lowercase()));

    ChangeReport {
        query_text,
        start: chart_range
            .map(|(start, _)| start.format("%Y-%m-%d").to_string())
            .unwrap_or_default(),
        end: chart_range
            .map(|(_, end)| end.format("%Y-%m-%d").to_string())
            .unwrap_or_default(),
        time_field: chart_field.label().to_string(),
        total,
        scanned,
        truncated: hit_limit,
        total_size,
        avg_size,
        folders,
        archives,
        types,
        time_bars,
        time_title,
        top_by_count,
        top_by_size,
        files,
        elapsed_ms,
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::{ffi::CString, mem::transmute_copy};

    type Client = *mut c_void;
    type SearchState = *mut c_void;
    type ResultList = *mut c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }

    struct Funcs {
        connect_w: unsafe extern "system" fn(*const u16) -> Client,
        destroy_client: unsafe extern "system" fn(Client) -> i32,
        create_state: unsafe extern "system" fn() -> SearchState,
        destroy_state: unsafe extern "system" fn(SearchState) -> i32,
        set_search_text_w: unsafe extern "system" fn(SearchState, *const u16) -> i32,
        add_property: unsafe extern "system" fn(SearchState, u32) -> i32,
        set_search_sort: unsafe extern "system" fn(SearchState, u32, i32) -> i32,
        set_viewport_offset: unsafe extern "system" fn(SearchState, usize) -> i32,
        set_viewport_count: unsafe extern "system" fn(SearchState, usize) -> i32,
        search: unsafe extern "system" fn(Client, SearchState) -> ResultList,
        destroy_list: unsafe extern "system" fn(ResultList) -> i32,
        get_count: unsafe extern "system" fn(ResultList) -> usize,
        get_viewport_count: unsafe extern "system" fn(ResultList) -> usize,
        get_u64: unsafe extern "system" fn(ResultList, usize, u32) -> u64,
        get_text_w: unsafe extern "system" fn(ResultList, usize, u32, *mut u16, usize) -> usize,
        get_last_error: unsafe extern "system" fn() -> u32,
    }

    impl Funcs {
        unsafe fn load(module: *mut c_void) -> Result<Self, String> {
            Ok(Self {
                connect_w: unsafe { symbol(module, "Everything3_ConnectW")? },
                destroy_client: unsafe { symbol(module, "Everything3_DestroyClient")? },
                create_state: unsafe { symbol(module, "Everything3_CreateSearchState")? },
                destroy_state: unsafe { symbol(module, "Everything3_DestroySearchState")? },
                set_search_text_w: unsafe { symbol(module, "Everything3_SetSearchTextW")? },
                add_property: unsafe { symbol(module, "Everything3_AddSearchPropertyRequest")? },
                set_search_sort: unsafe { symbol(module, "Everything3_SetSearchSort")? },
                set_viewport_offset: unsafe {
                    symbol(module, "Everything3_SetSearchViewportOffset")?
                },
                set_viewport_count: unsafe {
                    symbol(module, "Everything3_SetSearchViewportCount")?
                },
                search: unsafe { symbol(module, "Everything3_Search")? },
                destroy_list: unsafe { symbol(module, "Everything3_DestroyResultList")? },
                get_count: unsafe { symbol(module, "Everything3_GetResultListCount")? },
                get_viewport_count: unsafe {
                    symbol(module, "Everything3_GetResultListViewportCount")?
                },
                get_u64: unsafe { symbol(module, "Everything3_GetResultPropertyUINT64")? },
                get_text_w: unsafe { symbol(module, "Everything3_GetResultPropertyTextW")? },
                get_last_error: unsafe { symbol(module, "Everything3_GetLastError")? },
            })
        }
    }

    unsafe fn symbol<T: Copy>(module: *mut c_void, name: &str) -> Result<T, String> {
        let name = CString::new(name).map_err(|_| format!("非法的 SDK 函数名：{name}"))?;
        let proc = unsafe { GetProcAddress(module, name.as_ptr() as *const u8) };
        if proc.is_null() {
            Err(format!("Everything SDK 缺少函数：{name:?}"))
        } else {
            Ok(unsafe { transmute_copy(&proc) })
        }
    }

    struct Sdk {
        module: *mut c_void,
        client: Client,
        funcs: Funcs,
    }

    impl Sdk {
        fn connect() -> Result<Self, String> {
            let dll_path = ensure_dll()?;
            let wide_path = wide(&dll_path.to_string_lossy());
            let module = unsafe { LoadLibraryW(wide_path.as_ptr()) };
            if module.is_null() {
                return Err(format!("加载 Everything SDK 失败：{}", dll_path.display()));
            }

            let funcs = match unsafe { Funcs::load(module) } {
                Ok(funcs) => funcs,
                Err(error) => {
                    unsafe {
                        FreeLibrary(module);
                    }
                    return Err(error);
                }
            };

            let client = unsafe { (funcs.connect_w)(std::ptr::null()) };
            if client.is_null() {
                let error = unsafe { (funcs.get_last_error)() };
                unsafe {
                    FreeLibrary(module);
                }
                return Err(format!(
                    "连接 Everything 失败（0x{error:08X}），请确认 Everything 1.5 正在运行，且已连接 NAS 的网络索引"
                ));
            }

            Ok(Self {
                module,
                client,
                funcs,
            })
        }
    }

    impl Drop for Sdk {
        fn drop(&mut self) {
            unsafe {
                (self.funcs.destroy_client)(self.client);
                FreeLibrary(self.module);
            }
        }
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn ensure_dll() -> Result<PathBuf, String> {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        SDK_DLL.hash(&mut hasher);
        let dir = std::env::temp_dir()
            .join("file-toolbox")
            .join(format!("everything-sdk-{:016x}", hasher.finish()));
        fs::create_dir_all(&dir).map_err(|error| format!("创建 SDK 临时目录失败：{error}"))?;
        let path = dir.join("Everything3_x64.dll");
        let needs_write = fs::metadata(&path)
            .map(|meta| meta.len() != SDK_DLL.len() as u64)
            .unwrap_or(true);
        if needs_write {
            fs::write(&path, SDK_DLL).map_err(|error| format!("释放 SDK DLL 失败：{error}"))?;
        }
        Ok(path)
    }

    unsafe fn read_text(funcs: &Funcs, list: ResultList, index: usize, property: u32) -> String {
        let mut buffer = vec![0u16; 32_768];
        let mut length = unsafe {
            (funcs.get_text_w)(list, index, property, buffer.as_mut_ptr(), buffer.len())
        };
        if length == 0 {
            return String::new();
        }
        if length >= buffer.len() {
            buffer.resize(length + 1, 0);
            length = unsafe {
                (funcs.get_text_w)(list, index, property, buffer.as_mut_ptr(), buffer.len())
            };
        }
        String::from_utf16_lossy(&buffer[..length.min(buffer.len())])
    }

    pub fn run_query(query: &ChangeQuery) -> Result<ChangeReport, String> {
        let started = Instant::now();
        let query_text = query.search_text();
        let sdk = Sdk::connect()?;
        let state = unsafe { (sdk.funcs.create_state)() };
        if state.is_null() {
            return Err("Everything SDK 创建搜索状态失败".to_string());
        }

        let result = (|| -> Result<ChangeReport, String> {
            let search = wide(&query_text);
            if unsafe { (sdk.funcs.set_search_text_w)(state, search.as_ptr()) } == 0 {
                return Err("Everything 拒绝搜索表达式".to_string());
            }
            for property in [0u32, 1, 2, 5, 6] {
                if unsafe { (sdk.funcs.add_property)(state, property) } == 0 {
                    return Err(format!(
                        "Everything SDK 无法请求属性 {property}，请确认 Everything 版本支持 SDK v3"
                    ));
                }
            }

            // 先按体积降序，再按视口截断；这样默认前 10 万是最大的 10 万个文件，
            // 而不是索引自然顺序下碰巧排在前面的文件。
            if unsafe { (sdk.funcs.set_search_sort)(state, 2, 0) } == 0 {
                return Err("Everything SDK 无法按体积排序，请确认 Everything 版本支持 SDK v3".to_string());
            }

            let limit = query.limit.max(1);
            let _ = unsafe { (sdk.funcs.set_viewport_count)(state, PAGE_SIZE.min(limit)) };

            let mut files = Vec::new();
            let mut seen = HashSet::new();
            let mut total = 0u64;
            let mut hit_limit = false;
            let mut offset = 0usize;
            let mut first_page = true;

            loop {
                if !first_page {
                    let _ = unsafe { (sdk.funcs.set_viewport_offset)(state, offset) };
                }

                let list = unsafe { (sdk.funcs.search)(sdk.client, state) };
                if list.is_null() {
                    let error = unsafe { (sdk.funcs.get_last_error)() };
                    return Err(format!("Everything 搜索失败（0x{error:08X}）"));
                }

                let page_result = (|| -> Result<(Vec<ChangeFile>, usize, u64), String> {
                    let count = unsafe { (sdk.funcs.get_count)(list) } as u64;
                    let shown = unsafe { (sdk.funcs.get_viewport_count)(list) };
                    if first_page {
                        total = count;
                    }
                    let mut page = Vec::new();
                    for index in 0..shown {
                        if files.len() + page.len() >= limit {
                            break;
                        }
                        let path = unsafe { read_text(&sdk.funcs, list, index, 1) };
                        let name = unsafe { read_text(&sdk.funcs, list, index, 0) };
                        if path.is_empty() && name.is_empty() {
                            continue;
                        }
                        let full_path = join_path(&path, &name);
                        if !seen.insert(full_path.to_lowercase()) {
                            continue;
                        }
                        let size = unsafe { (sdk.funcs.get_u64)(list, index, 2) };
                        let size = if size == u64::MAX { 0 } else { size };
                        let created = filetime_to_unix(unsafe {
                            (sdk.funcs.get_u64)(list, index, 6)
                        });
                        let modified = filetime_to_unix(unsafe {
                            (sdk.funcs.get_u64)(list, index, 5)
                        });
                        page.push(ChangeFile {
                            path: full_path.clone(),
                            name: name.clone(),
                            size,
                            created,
                            modified,
                            folder: group_folder(&full_path, &query.scope),
                            extension: extension_of(&name),
                        });
                    }
                    Ok((page, shown, count))
                })();

                unsafe {
                    (sdk.funcs.destroy_list)(list);
                }
                let (page, shown, count) = page_result?;
                files.extend(page);

                let previous = offset;
                offset = offset.saturating_add(shown);
                first_page = false;

                if files.len() >= limit {
                    hit_limit = true;
                }

                if shown == 0 || offset <= previous || offset as u64 >= count || files.len() >= limit
                {
                    break;
                }
            }

            let elapsed_ms = started.elapsed().as_millis();
            Ok(build_report(
                query,
                query_text,
                total,
                hit_limit,
                files,
                elapsed_ms,
            ))
        })();

        unsafe {
            (sdk.funcs.destroy_state)(state);
        }
        result
    }

    pub fn enumerate_scope_files<F, P>(
        scope: &str,
        include_subdirs: bool,
        limit: usize,
        on_file: &mut F,
        on_progress: &mut P,
    ) -> Result<FileEnumSummary, String>
    where
        F: FnMut(ChangeFile) -> bool,
        P: FnMut(u64, u64),
    {
        let search_text = scope_search_text(scope, include_subdirs)
            .ok_or_else(|| "查重路径为空".to_string())?;
        let sdk = Sdk::connect()?;
        let state = unsafe { (sdk.funcs.create_state)() };
        if state.is_null() {
            return Err("Everything SDK 创建搜索状态失败".to_string());
        }

        let result = (|| -> Result<FileEnumSummary, String> {
            let search = wide(&search_text);
            if unsafe { (sdk.funcs.set_search_text_w)(state, search.as_ptr()) } == 0 {
                return Err("Everything 拒绝查重搜索表达式".to_string());
            }
            for property in [0u32, 1, 2, 5, 6] {
                if unsafe { (sdk.funcs.add_property)(state, property) } == 0 {
                    return Err(format!(
                        "Everything SDK 无法请求属性 {property}，请确认 Everything 版本支持 SDK v3"
                    ));
                }
            }

            let page_limit = if limit > 0 {
                PAGE_SIZE.min(limit)
            } else {
                PAGE_SIZE
            };
            let _ = unsafe { (sdk.funcs.set_viewport_count)(state, page_limit) };

            let mut summary = FileEnumSummary::default();
            let mut offset = 0usize;
            let mut first_page = true;

            loop {
                if !first_page {
                    let _ = unsafe { (sdk.funcs.set_viewport_offset)(state, offset) };
                }

                let list = unsafe { (sdk.funcs.search)(sdk.client, state) };
                if list.is_null() {
                    let error = unsafe { (sdk.funcs.get_last_error)() };
                    return Err(format!("Everything 查重搜索失败（0x{error:08X}）"));
                }

                let page_result = (|| -> Result<(usize, u64), String> {
                    let count = unsafe { (sdk.funcs.get_count)(list) } as u64;
                    if first_page {
                        summary.total = count;
                    }
                    let shown = unsafe { (sdk.funcs.get_viewport_count)(list) };
                    for index in 0..shown {
                        if limit > 0 && summary.emitted >= limit as u64 {
                            break;
                        }
                        let path = unsafe { read_text(&sdk.funcs, list, index, 1) };
                        let name = unsafe { read_text(&sdk.funcs, list, index, 0) };
                        if path.is_empty() && name.is_empty() {
                            continue;
                        }
                        let full_path = join_path(&path, &name);
                        let size = unsafe { (sdk.funcs.get_u64)(list, index, 2) };
                        let size = if size == u64::MAX { 0 } else { size };
                        let created = filetime_to_unix(unsafe {
                            (sdk.funcs.get_u64)(list, index, 6)
                        });
                        let modified = filetime_to_unix(unsafe {
                            (sdk.funcs.get_u64)(list, index, 5)
                        });
                        let file = ChangeFile {
                            path: full_path.clone(),
                            name,
                            size,
                            created,
                            modified,
                            folder: group_folder(&full_path, scope),
                            extension: extension_of(&full_path),
                        };
                        summary.emitted = summary.emitted.saturating_add(1);
                        if !on_file(file) {
                            summary.cancelled = true;
                            break;
                        }
                    }
                    Ok((shown, count))
                })();

                unsafe {
                    (sdk.funcs.destroy_list)(list);
                }
                let (shown, count) = page_result?;
                on_progress(summary.emitted, summary.total);

                let previous = offset;
                offset = offset.saturating_add(shown);
                first_page = false;

                if summary.cancelled
                    || shown == 0
                    || offset <= previous
                    || offset as u64 >= count
                    || (limit > 0 && summary.emitted >= limit as u64)
                {
                    break;
                }
            }

            Ok(summary)
        })();

        unsafe {
            (sdk.funcs.destroy_state)(state);
        }
        result
    }
}

#[cfg(not(windows))]
pub fn run_query(_query: &ChangeQuery) -> Result<ChangeReport, String> {
    Err("文件变化分析仅支持 Windows".to_string())
}

#[cfg(not(windows))]
pub fn enumerate_scope_files<F, P>(
    _scope: &str,
    _include_subdirs: bool,
    _limit: usize,
    _on_file: &mut F,
    _on_progress: &mut P,
) -> Result<FileEnumSummary, String>
where
    F: FnMut(ChangeFile) -> bool,
    P: FnMut(u64, u64),
{
    Err("重复项分析仅支持 Windows".to_string())
}

#[cfg(windows)]
pub use win::{enumerate_scope_files, run_query};

/// CLI 时间参数：优先接受分钟级写法；为兼容旧命令，也接受纯日期。
fn parse_cli_datetime(value: &str, label: &str, end_of_day: bool) -> Result<NaiveDateTime, String> {
    for format in ["%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"] {
        if let Ok(value) = NaiveDateTime::parse_from_str(value, format) {
            return Ok(value);
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        let time = if end_of_day {
            date.and_hms_opt(23, 59, 0)
        } else {
            date.and_hms_opt(0, 0, 0)
        };
        if let Some(value) = time {
            return Ok(value);
        }
    }
    Err(format!("{label}时间格式错误：{value}（应为 YYYY-MM-DD HH:mm）"))
}

pub fn run_probe() -> Result<(), String> {
    let mut scope = String::new();
    let mut created_start: Option<NaiveDateTime> = None;
    let mut created_end: Option<NaiveDateTime> = None;
    let mut modified_start: Option<NaiveDateTime> = None;
    let mut modified_end: Option<NaiveDateTime> = None;
    let mut stale_days: Option<u32> = None;
    let mut min_size_mb = 0u64;
    let mut max_size_mb = 0u64;
    let mut include_subdirs = false;
    let mut group_mode = GroupMode::TopFolder;
    let mut limit = DEFAULT_LIMIT;
    let mut csv: Option<PathBuf> = None;

    let mut args = std::env::args()
        .skip(1)
        .filter(|arg| arg != "--changes-probe");
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scope" | "--root" => scope = args.next().unwrap_or_default(),
            "--start" | "--created-start" => {
                let value = args.next().ok_or_else(|| {
                    format!("{arg} 后需要 YYYY-MM-DD HH:mm")
                })?;
                created_start = Some(parse_cli_datetime(&value, "创建开始", false)?);
            }
            "--end" | "--created-end" => {
                let value = args.next().ok_or_else(|| {
                    format!("{arg} 后需要 YYYY-MM-DD HH:mm")
                })?;
                created_end = Some(parse_cli_datetime(&value, "创建结束", true)?);
            }
            "--modified-start" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--modified-start 后需要 YYYY-MM-DD HH:mm".to_string())?;
                modified_start = Some(parse_cli_datetime(&value, "修改开始", false)?);
            }
            "--modified-end" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--modified-end 后需要 YYYY-MM-DD HH:mm".to_string())?;
                modified_end = Some(parse_cli_datetime(&value, "修改结束", true)?);
            }
            "--stale-days" | "--not-modified-days" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("{arg} 后需要天数"))?;
                stale_days = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| format!("未修改天数格式错误：{value}"))?
                        .max(1),
                );
            }
            "--min-mb" | "--size-min-mb" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("{arg} 后需要数字"))?;
                min_size_mb = value
                    .parse::<u64>()
                    .map_err(|_| format!("最小大小格式错误：{value}"))?;
            }
            "--max-mb" | "--size-max-mb" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("{arg} 后需要数字"))?;
                max_size_mb = value
                    .parse::<u64>()
                    .map_err(|_| format!("最大大小格式错误：{value}"))?;
            }
            "--subdirs" | "--include-subdirs" => include_subdirs = true,
            "--by-parent" | "--parent-folders" => group_mode = GroupMode::ParentFolder,
            "--limit" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--limit 后需要数字".to_string())?;
                limit = value
                    .parse::<usize>()
                    .map_err(|_| format!("limit 格式错误：{value}"))?
                    .max(1);
            }
            "--csv" => {
                csv = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| "--csv 后需要路径".to_string())?,
                ));
            }
            "--help" | "-h" => {
                println!(
                    "用法：ft-app --changes-probe [--scope 路径或Everything语法] [--start 'YYYY-MM-DD HH:mm' --end 'YYYY-MM-DD HH:mm']\n\
                     \t[--modified-start 'YYYY-MM-DD HH:mm' --modified-end 'YYYY-MM-DD HH:mm']\n\
                     \t[--stale-days N]\n\
                     \t[--min-mb N] [--max-mb N] [--subdirs] [--by-parent] [--limit N] [--csv 文件]\n\
                     提示：时间也可写成 YYYY-MM-DDTHH:mm；只写日期时，开始按 00:00、结束按 23:59 处理。"
                );
                return Ok(());
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }

    let created = match (created_start, created_end) {
        (None, None) => None,
        (Some(start), Some(end)) if start <= end => Some(DateRange { start, end }),
        (Some(_), Some(_)) => return Err("创建开始时间不能晚于结束时间".to_string()),
        _ => return Err("创建时间范围需要同时填写开始和结束时间".to_string()),
    };
    let modified = match (modified_start, modified_end) {
        (None, None) => None,
        (Some(start), Some(end)) if start <= end => Some(DateRange { start, end }),
        (Some(_), Some(_)) => return Err("修改开始时间不能晚于结束时间".to_string()),
        _ => return Err("修改时间范围需要同时填写开始和结束时间".to_string()),
    };
    let stale_before = stale_days.map(|days| {
        Local::now().naive_local() - Duration::days(i64::from(days))
    });
    if max_size_mb > 0 && min_size_mb > max_size_mb {
        return Err("最小大小不能大于最大大小".to_string());
    }
    let size = if min_size_mb == 0 && max_size_mb == 0 {
        None
    } else {
        Some(SizeRange {
            min_mb: min_size_mb,
            max_mb: max_size_mb,
        })
    };

    let query = ChangeQuery {
        scope,
        created,
        modified,
        stale_before,
        size,
        include_subdirs,
        group_mode,
        limit,
    };

    println!("查询：{}", query.search_text());
    let report = run_query(&query)?;
    println!(
        "文件：{} / 总数 {}（{}）· 总大小 {} · 用时 {} ms",
        report.scanned,
        report.total,
        if report.truncated { "已截断" } else { "完整" },
        format_bytes(report.total_size),
        report.elapsed_ms
    );
    println!(
        "范围：{} ~ {} · {}",
        report.start, report.end, report.time_field
    );
    if let Some(folder) = &report.top_by_count {
        println!(
            "数量最多：{} · {} 个 · {}",
            folder.folder,
            folder.count,
            format_bytes(folder.size)
        );
    }
    if let Some(folder) = &report.top_by_size {
        println!(
            "体积最多：{} · {} 个 · {}",
            folder.folder,
            folder.count,
            format_bytes(folder.size)
        );
    }
    for folder in report.folders.iter().take(10) {
        println!(
            "  {:<48} {:>6} 个  {:>10}",
            folder.folder,
            folder.count,
            format_bytes(folder.size)
        );
    }
    for file_type in report.types.iter().take(8) {
        println!(
            "  {:<10} {:>6} 个  {:>10}",
            file_type.extension,
            file_type.count,
            format_bytes(file_type.size)
        );
    }
    if let Some(path) = csv {
        report.write_csv(&path)?;
        println!("CSV：{}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(hour, minute, 0)
            .unwrap()
    }

    fn query() -> ChangeQuery {
        ChangeQuery {
            scope: r"\\192.168.1.5\BaiduNetdiskDownload".to_string(),
            created: Some(DateRange {
                start: dt(2026, 10, 30, 0, 0),
                end: dt(2026, 11, 4, 23, 59),
            }),
            modified: None,
            stale_before: None,
            size: Some(SizeRange {
                min_mb: 10,
                max_mb: 0,
            }),
            include_subdirs: true,
            group_mode: GroupMode::TopFolder,
            limit: 1000,
        }
    }

    #[test]
    fn search_text_contains_scope_created_and_size() {
        let text = query().search_text();
        assert!(text.contains(r#"\\192.168.1.5\BaiduNetdiskDownload\"#));
        assert!(text.contains("dc:2026-10-30T00:00..2026-11-04T23:59"));
        assert!(!text.contains("dm:"));
        assert!(text.contains("file:"));
        assert!(text.contains("size:>=10mb"));
        assert!(!text.contains("ext:"));
        assert!(!text.contains("parent:"));
    }

    #[test]
    fn parent_scope_used_when_subdirs_disabled() {
        let mut query = query();
        query.include_subdirs = false;
        let text = query.search_text();
        assert!(text.contains(r#"parent:"\\192.168.1.5\BaiduNetdiskDownload""#));
        assert!(!text.contains(r#""\\192.168.1.5\BaiduNetdiskDownload\""#));
    }

    #[test]
    fn modified_and_size_range_are_optional() {
        let mut query = query();
        query.created = None;
        query.modified = Some(DateRange {
            start: dt(2026, 11, 1, 8, 30),
            end: dt(2026, 11, 2, 18, 5),
        });
        query.size = Some(SizeRange {
            min_mb: 2,
            max_mb: 8,
        });
        let text = query.search_text();
        assert!(!text.contains("dc:"));
        assert!(text.contains("dm:2026-11-01T08:30..2026-11-02T18:05"));
        assert!(text.contains("size:2mb..8mb"));
    }

    #[test]
    fn stale_filter_uses_open_ended_minute_timestamp() {
        let mut query = query();
        query.created = None;
        query.stale_before = Some(dt(2026, 11, 1, 9, 15));
        let text = query.search_text();
        assert!(text.contains("dm:<2026-11-01T09:15"));
        assert!(!text.contains("dc:"));
    }

    #[test]
    fn advanced_scope_is_preserved() {
        let mut query = query();
        query.scope = r#"ext:jpg;png dm:today parent:"D:\Photos""#.to_string();
        query.created = None;
        query.size = None;
        let text = query.search_text();
        assert!(text.starts_with(r#"ext:jpg;png dm:today parent:"D:\Photos""#));
        assert!(!text.contains(r#""D:\Photos\""#));
    }

    #[test]
    fn path_scope_detection() {
        assert!(is_path_scope(r"D:\Photos"));
        assert!(is_path_scope(r"\\nas\share\Photos"));
        assert!(is_path_scope(r#""\\nas\share\My Photos""#));
        assert!(!is_path_scope("dc:today"));
        assert!(!is_path_scope(r"D:\Photos ext:jpg"));
        assert!(!is_path_scope(r#"parent:"D:\Photos""#));
        // 空格分隔是关键词，不再整段当路径。
        assert!(!is_path_scope(r"D:\Photos 街拍"));
        assert!(!is_path_scope(r#""D:\My Photos" 街拍"#));
    }

    #[test]
    fn scope_keywords_use_everything_and_semantics() {
        // 多个词原样交给 Everything 做 AND，不再把路径整段包成字面量。
        assert_eq!(
            scope_search_text(r"D:\摄影\样片 街拍 夜景", true).unwrap(),
            r"D:\摄影\样片 街拍 夜景"
        );
        // 非递归时第一个词用 `parent:` 精确限定当前目录，其余词仍是关键词。
        assert_eq!(
            scope_search_text(r"D:\Photos 街拍", false).unwrap(),
            r#"parent:"D:\Photos" 街拍"#
        );
        // 只有关键词：原样交给 Everything。
        assert_eq!(scope_search_text("街拍 夜景", true).unwrap(), "街拍 夜景");
        // 带空格的路径不写引号也照常按词匹配。
        assert_eq!(
            scope_search_text(r"D:\My Photos", true).unwrap(),
            r"D:\My Photos"
        );
        // 单个路径词才补结尾反斜杠，压住同名兄弟目录。
        assert_eq!(
            scope_search_text(r"D:\Photos", true).unwrap(),
            r"D:\Photos\"
        );
        // 用户自己写了引号就保留引号，整体当短语。
        assert_eq!(
            scope_search_text(r#""D:\My Photos" 街拍"#, true).unwrap(),
            r#""D:\My Photos\" 街拍"#
        );
        assert_eq!(
            scope_search_text(r#""D:\My Photos""#, true).unwrap(),
            r#""D:\My Photos\""#
        );
        // 引号里不是路径时整段当表达式。
        assert_eq!(
            scope_search_text(r#""my phrase" ext:jpg"#, true).unwrap(),
            r#""my phrase" ext:jpg"#
        );
    }

    #[test]
    fn grouping_root_skips_trailing_keywords() {
        let full = r"D:\摄影\样片\街拍\520mojing\a.jpg";
        assert_eq!(group_folder(full, r"D:\摄影\样片 街拍"), "街拍");
        assert_eq!(group_folder(full, r#""D:\摄影\样片\" 街拍"#), "街拍");
    }

    #[test]
    fn group_folders_by_top_folder() {
        let full = r"\\192.168.1.5\BaiduNetdiskDownload\2026.9.27\RAW\a.jpg";
        let root = r"\\192.168.1.5\BaiduNetdiskDownload";
        assert_eq!(group_folder(full, root), "2026.9.27");
        assert_eq!(
            group_folder(r"\\nas\share\a.jpg", r"\\nas\share"),
            "(根目录)"
        );
    }

    #[test]
    fn group_folders_from_advanced_scope_path() {
        let full = r"\\192.168.1.5\BaiduNetdiskDownload\2026.6.14居家人像\a.arw";
        let scope = r#""\\192.168.1.5\BaiduNetdiskDownload\" ext:arw"#;
        assert_eq!(group_folder(full, scope), "2026.6.14居家人像");
    }

    fn make_file(path: &str, size: u64, folder: &str) -> ChangeFile {
        ChangeFile {
            path: path.to_string(),
            name: path.rsplit('\\').next().unwrap_or(path).to_string(),
            size,
            created: None,
            modified: None,
            folder: folder.to_string(),
            extension: "JPG".to_string(),
        }
    }

    #[test]
    fn folder_ranking_is_sorted_by_size_not_count() {
        let mut query = query();
        query.scope = r"D:\Photos".to_string();
        query.created = None;
        query.size = None;
        query.group_mode = GroupMode::TopFolder;
        let files = vec![
            make_file(r"D:\Photos\A\1.jpg", 10, "A"),
            make_file(r"D:\Photos\A\2.jpg", 10, "A"),
            make_file(r"D:\Photos\A\3.jpg", 10, "A"),
            make_file(r"D:\Photos\B\large.jpg", 100, "B"),
        ];
        let report = build_report(&query, String::new(), 4, false, files, 1);
        assert_eq!(report.folders[0].folder, "B");
        assert_eq!(report.folders[0].size, 100);
        assert_eq!(report.folders[0].path, r"D:\Photos\B");
        assert_eq!(report.folders[1].folder, "A");
        assert_eq!(report.folders[1].path, r"D:\Photos\A");
        assert_eq!(report.top_by_count.as_ref().unwrap().folder, "A");
        assert_eq!(report.top_by_size.as_ref().unwrap().folder, "B");
    }

    #[test]
    fn truncated_is_set_only_when_the_limit_was_hit() {
        let query = query();
        let files = vec![make_file(r"D:\Photos\A\1.jpg", 10, "A")];

        let complete = build_report(&query, String::new(), 2, false, files.clone(), 1);
        assert!(!complete.truncated);

        let truncated = build_report(&query, String::new(), 2, true, files, 1);
        assert!(truncated.truncated);
    }

    #[test]
    fn grouped_folder_path_rebuilds_scope_relative_folder() {
        assert_eq!(
            grouped_folder_path("2026", r"D:\Photos\2026\a.jpg", r"D:\Photos"),
            r"D:\Photos\2026"
        );
        assert_eq!(
            grouped_folder_path(
                "(根目录)",
                r"\\nas\share\a.jpg",
                r"\\nas\share"
            ),
            r"\\nas\share"
        );
        assert_eq!(
            grouped_folder_path(r"\\nas\share\2026", r"\\nas\share\2026\a.jpg", ""),
            r"\\nas\share\2026"
        );
    }

    #[test]
    fn archive_detection_is_case_insensitive() {
        assert!(is_archive_file("a.zip"));
        assert!(is_archive_file("a.RAR"));
        assert!(is_archive_file("a.tar.gz"));
        assert!(is_archive_file("a.7z"));
        assert!(!is_archive_file("a.jpg"));
        assert!(!is_archive_file("a.zip.txt"));
    }

    #[test]
    fn archive_summary_is_sorted_by_size() {
        let mut query = query();
        query.scope = r"D:\Photos".to_string();
        query.created = None;
        query.size = None;
        let files = vec![
            make_file(r"D:\Photos\A\small.zip", 50, "A"),
            make_file(r"D:\Photos\A\big.rar", 200, "A"),
            make_file(r"D:\Photos\A\photo.jpg", 10, "A"),
        ];
        let report = build_report(&query, String::new(), 3, false, files, 1);
        assert_eq!(report.archives.count, 2);
        assert_eq!(report.archives.size, 250);
        assert_eq!(report.archives.files[0].name, "big.rar");
        assert_eq!(report.archives.files[1].name, "small.zip");
        assert_eq!(report.archives.files[0].folder, "A");
    }

    #[test]
    fn top_folder_with_empty_root_uses_drive_or_share() {
        assert_eq!(group_folder(r"D:\Photos\2026\a.jpg", ""), r"D:\Photos");
        assert_eq!(
            group_folder(r"\\nas\share\Photos\2026\a.jpg", ""),
            r"\\nas\share\Photos"
        );
        assert_eq!(
            group_folder(r"\\nas\share\a.jpg", ""),
            r"\\nas\share"
        );
    }

    #[test]
    fn parent_folder_groups_by_actual_containing_folder() {
        let root = r"\\192.168.1.5\BaiduNetdiskDownload";
        assert_eq!(
            group_parent_folder(
                r"\\192.168.1.5\BaiduNetdiskDownload\2026.9.27\RAW\a.arw",
                root
            ),
            r"2026.9.27\RAW"
        );
        assert_eq!(
            group_parent_folder(r"\\192.168.1.5\BaiduNetdiskDownload\a.jpg", root),
            "(根目录)"
        );
        assert_eq!(
            group_parent_folder(r"D:\Photos\2026\a.jpg", r"D:\Photos"),
            "2026"
        );
    }

    #[test]
    fn time_bars_use_size_for_height_and_labels() {
        let files = vec![
            ChangeFile {
                path: r"D:\Photos\small.jpg".to_string(),
                name: "small.jpg".to_string(),
                size: 100,
                created: Some(
                    Local
                        .with_ymd_and_hms(2026, 10, 30, 10, 0, 0)
                        .single()
                        .unwrap()
                        .timestamp(),
                ),
                modified: None,
                folder: "Photos".to_string(),
                extension: "JPG".to_string(),
            },
            ChangeFile {
                path: r"D:\Photos\large.jpg".to_string(),
                name: "large.jpg".to_string(),
                size: 300,
                created: Some(
                    Local
                        .with_ymd_and_hms(2026, 10, 31, 10, 0, 0)
                        .single()
                        .unwrap()
                        .timestamp(),
                ),
                modified: None,
                folder: "Photos".to_string(),
                extension: "JPG".to_string(),
            },
        ];
        let (bars, _) = build_time_bars(
            &files,
            TimeField::Created,
            Some((
                NaiveDate::from_ymd_opt(2026, 10, 30).unwrap(),
                NaiveDate::from_ymd_opt(2026, 10, 31).unwrap(),
            )),
        );
        assert_eq!(bars.len(), 2);
        assert!((bars[0].height - 1.0 / 3.0).abs() < 0.001);
        assert_eq!(bars[0].size, 100);
        assert!((bars[1].height - 1.0).abs() < 0.001);
        assert_eq!(bars[1].size, 300);
    }

    #[test]
    fn compact_byte_labels_stay_short() {
        assert_eq!(format_bytes_compact(2_605_364_641), "2.4G");
        assert_eq!(format_bytes_compact(530 * 1024 * 1024), "530M");
        assert_eq!(format_bytes_compact(5 * 1024 * 1024), "5.0M");
        assert_eq!(format_bytes_compact(512 * 1024), "512K");
    }

    #[test]
    fn percent_text_rounds_but_marks_tiny_shares() {
        assert_eq!(format_percent(0.05), "5%");
        assert_eq!(format_percent(0.456), "46%");
        assert_eq!(format_percent(0.0004), "<1%");
        assert_eq!(format_percent(0.0), "0%");
    }

    #[test]
    fn filetime_epoch_is_zero() {
        assert_eq!(filetime_to_unix(116_444_736_000_000_000), Some(0));
        assert_eq!(
            filetime_to_unix(116_444_736_000_000_000 + 10_000_000),
            Some(1)
        );
        assert_eq!(filetime_to_unix(u64::MAX), None);
    }

    #[test]
    fn csv_escapes_commas_and_quotes() {
        assert_eq!(csv_escape("a,b"), "\"a,b\"");
        assert_eq!(csv_escape("a\"b"), "\"a\"\"b\"");
        assert_eq!(csv_escape("plain"), "plain");
    }
}
