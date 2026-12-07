use crate::changes::{self, ChangeFile};
use crate::fsops;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeepRule {
    ShortPath,
    LongPath,
    Oldest,
    Newest,
}

impl KeepRule {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::LongPath,
            2 => Self::Oldest,
            3 => Self::Newest,
            _ => Self::ShortPath,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ShortPath => "路径短优先",
            Self::LongPath => "路径长优先",
            Self::Oldest => "修改时间早优先",
            Self::Newest => "修改时间新优先",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortMode {
    SizeDesc,
    ReclaimDesc,
    CopiesDesc,
    MtimeGapDesc,
}

impl SortMode {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::ReclaimDesc,
            2 => Self::CopiesDesc,
            3 => Self::MtimeGapDesc,
            _ => Self::SizeDesc,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::SizeDesc => "单文件大小 ↓",
            Self::ReclaimDesc => "可释放空间 ↓",
            Self::CopiesDesc => "重复份数 ↓",
            Self::MtimeGapDesc => "修改时间差 ↓",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Disk,
    Group,
    Folder,
}

impl ViewMode {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Group,
            2 => Self::Folder,
            _ => Self::Disk,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RootSpec {
    pub raw: String,
    pub normalized: String,
    pub disk: String,
}

impl RootSpec {
    pub fn new(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().trim_matches('"').trim();
        if trimmed.is_empty() {
            return None;
        }
        let normalized = normalize_path(trimmed);
        if normalized.is_empty() {
            return None;
        }
        Some(Self {
            raw: trimmed.to_string(),
            normalized,
            disk: disk_of_path(trimmed),
        })
    }
}

#[derive(Clone, Debug)]
pub struct DupFile {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub created: Option<i64>,
    pub modified: Option<i64>,
    pub disk: String,
    pub root_index: usize,
    pub rel_dir: String,
    pub depth: usize,
}

impl DupFile {
    pub fn folder_path(&self) -> String {
        Path::new(&self.path)
            .parent()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug)]
pub struct DupGroup {
    pub id: usize,
    pub name: String,
    pub size: u64,
    pub files: Vec<DupFile>,
    pub mtime_min: Option<i64>,
    pub mtime_max: Option<i64>,
}

impl DupGroup {
    pub fn disk_count(&self) -> usize {
        let mut disks = HashSet::new();
        for file in &self.files {
            disks.insert(file.disk.to_lowercase());
        }
        disks.len()
    }

    pub fn cross_disk(&self) -> bool {
        self.disk_count() > 1
    }

    pub fn mtime_gap(&self) -> i64 {
        match (self.mtime_min, self.mtime_max) {
            (Some(min), Some(max)) => max.saturating_sub(min),
            _ => 0,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ScanStats {
    pub scanned: u64,
    pub total: u64,
    pub duplicate_files: usize,
    pub groups: usize,
    pub reclaimable: u64,
    pub elapsed_ms: u128,
    pub fallback_roots: usize,
    pub skipped: u64,
}

#[derive(Clone, Debug)]
pub struct DupScan {
    pub roots: Vec<RootSpec>,
    pub groups: Vec<DupGroup>,
    pub stats: ScanStats,
}

#[derive(Clone, Debug)]
pub struct ScanProgress {
    pub scanned: u64,
    pub total: u64,
    pub groups: usize,
    pub phase: &'static str,
}

#[derive(Clone, Debug)]
pub struct ScanOptions {
    pub roots: Vec<String>,
    pub include_subdirs: bool,
    pub same_mtime: bool,
    pub keep_rule: KeepRule,
}

impl ScanOptions {
    pub fn root_specs(&self) -> Vec<RootSpec> {
        let mut seen = HashSet::new();
        let mut roots = Vec::new();
        for raw in &self.roots {
            let Some(spec) = RootSpec::new(raw) else {
                continue;
            };
            let key = spec.normalized.to_lowercase();
            if !seen.insert(key) {
                continue;
            }
            roots.push(spec);
        }
        roots
    }
}

fn normalize_path(path: &str) -> String {
    let mut value = path.replace('/', "\\");
    while value.len() > 3 && value.ends_with('\\') {
        value.pop();
    }
    if value.len() == 2 && value.as_bytes()[1] == b':' {
        value.push('\\');
    }
    value
}

pub fn disk_of_path(path: &str) -> String {
    let value = path.replace('/', "\\");
    if value.len() >= 2 && value.as_bytes()[1] == b':' {
        return value[..2].to_ascii_uppercase();
    }
    if value.starts_with("\\\\") {
        let parts: Vec<&str> = value
            .trim_start_matches('\\')
            .split('\\')
            .filter(|part| !part.is_empty())
            .collect();
        if parts.len() >= 2 {
            return format!("\\\\{}\\{}", parts[0], parts[1]);
        }
    }
    Path::new(path)
        .components()
        .next()
        .map(|part| part.as_os_str().to_string_lossy().to_string())
        .filter(|part| !part.is_empty())
        .unwrap_or_else(|| "未知磁盘".to_string())
}

fn strip_root_prefix(path: &str, root: &str) -> Option<String> {
    let path_norm = path.replace('/', "\\");
    let mut root_norm = root.replace('/', "\\");
    if root_norm.ends_with('\\') {
        root_norm.pop();
    }
    if path_norm.len() < root_norm.len() {
        return None;
    }
    if !path_norm[..root_norm.len()].eq_ignore_ascii_case(&root_norm) {
        return None;
    }
    let rest = &path_norm[root_norm.len()..];
    if !rest.is_empty() && !rest.starts_with('\\') {
        return None;
    }
    Some(rest.trim_start_matches('\\').to_string())
}

fn best_root(path: &str, roots: &[RootSpec]) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for (index, root) in roots.iter().enumerate() {
        if strip_root_prefix(path, &root.normalized).is_some() {
            let len = root.normalized.len();
            if best.map(|(_, best_len)| len > best_len).unwrap_or(true) {
                best = Some((index, len));
            }
        }
    }
    best.map(|(index, _)| index)
}

fn should_skip_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("\\$recycle.bin\\")
        || lower.ends_with("\\$recycle.bin")
        || lower.contains("\\system volume information\\")
        || lower.ends_with("\\system volume information")
        || lower.contains("\\windows\\winsxs\\")
}

fn rel_dir_and_depth(path: &str, root: &str) -> (String, usize) {
    let Some(rest) = strip_root_prefix(path, root) else {
        return (String::new(), 0);
    };
    let parent = Path::new(&rest)
        .parent()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let parent = parent.trim_matches('\\').to_string();
    let depth = if parent.is_empty() {
        0
    } else {
        parent.split('\\').filter(|part| !part.is_empty()).count()
    };
    (parent, depth)
}

fn mtime_bucket(value: Option<i64>) -> Option<i64> {
    value.map(|seconds| seconds.div_euclid(2))
}

#[allow(clippy::too_many_arguments)]
fn insert_scan_file(
    path: String,
    name: String,
    size: u64,
    created: Option<i64>,
    modified: Option<i64>,
    roots: &[RootSpec],
    fallback_root: usize,
    same_mtime: bool,
    seen_paths: &mut HashSet<String>,
    groups: &mut HashMap<(String, u64, Option<i64>), Vec<DupFile>>,
    scanned: &mut u64,
    skipped: &mut u64,
) {
    if should_skip_path(&path) {
        *skipped = skipped.saturating_add(1);
        return;
    }
    if !seen_paths.insert(path.to_lowercase()) {
        return;
    }
    let root_index = best_root(&path, roots).unwrap_or(fallback_root);
    let (rel_dir, depth) = rel_dir_and_depth(&path, &roots[root_index].normalized);
    let file = DupFile {
        path,
        name,
        size,
        created,
        modified,
        disk: roots[root_index].disk.clone(),
        root_index,
        rel_dir,
        depth,
    };
    let key = (
        file.name.to_lowercase(),
        file.size,
        if same_mtime {
            mtime_bucket(file.modified)
        } else {
            None
        },
    );
    groups.entry(key).or_default().push(file);
    *scanned = scanned.saturating_add(1);
}

/// 扫描多个查重路径。`on_progress` 会从工作线程被频繁调用。
pub fn scan<F>(
    options: &ScanOptions,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<DupScan, String>
where
    F: FnMut(ScanProgress),
{
    let started = Instant::now();
    let roots = options.root_specs();
    if roots.is_empty() {
        return Err("请至少添加一个有效的查重路径".to_string());
    }

    // 先扫最长路径：路径嵌套时，文件归到最具体的根，外层根不会重复计数。
    let mut scan_order: Vec<usize> = (0..roots.len()).collect();
    scan_order.sort_by(|a, b| {
        roots[*b]
            .normalized
            .len()
            .cmp(&roots[*a].normalized.len())
    });

    let mut groups: HashMap<(String, u64, Option<i64>), Vec<DupFile>> = HashMap::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut scanned = 0u64;
    let mut total = 0u64;
    let mut fallback_roots = 0usize;
    let mut skipped = 0u64;

    for root_index in scan_order {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let root = &roots[root_index];
        let mut add_file = |file: ChangeFile| -> bool {
            if cancel.load(Ordering::SeqCst) {
                return false;
            }
            insert_scan_file(
                file.path,
                file.name,
                file.size,
                file.created,
                file.modified,
                &roots,
                root_index,
                options.same_mtime,
                &mut seen_paths,
                &mut groups,
                &mut scanned,
                &mut skipped,
            );
            true
        };

        let mut progress = |emitted: u64, root_total: u64| {
            on_progress(ScanProgress {
                scanned: emitted,
                total: root_total,
                groups: 0,
                phase: "扫描目录",
            });
        };

        let result = changes::enumerate_scope_files(
            &root.raw,
            options.include_subdirs,
            usize::MAX,
            &mut add_file,
            &mut progress,
        );

        match result {
            Ok(summary) => {
                total = total.saturating_add(summary.total);
                if summary.emitted == 0 && summary.total == 0 {
                    fallback_roots += 1;
                    scan_walk_root(
                        root,
                        root_index,
                        &roots,
                        options.same_mtime,
                        cancel,
                        &mut seen_paths,
                        &mut groups,
                        &mut scanned,
                        &mut total,
                        &mut skipped,
                    )?;
                }
            }
            Err(_) => {
                fallback_roots += 1;
                scan_walk_root(
                    root,
                    root_index,
                    &roots,
                    options.same_mtime,
                    cancel,
                    &mut seen_paths,
                    &mut groups,
                    &mut scanned,
                    &mut total,
                    &mut skipped,
                )?;
            }
        }

        on_progress(ScanProgress {
            scanned,
            total,
            groups: groups.values().filter(|files| files.len() > 1).count(),
            phase: "扫描目录",
        });
    }

    if cancel.load(Ordering::SeqCst) {
        return Err("已取消查重".to_string());
    }

    let mut result_groups: Vec<DupGroup> = groups
        .into_iter()
        .filter_map(|((name, size, _), files)| {
            if files.len() < 2 {
                return None;
            }
            let mtime_min = files.iter().filter_map(|file| file.modified).min();
            let mtime_max = files.iter().filter_map(|file| file.modified).max();
            Some(DupGroup {
                id: 0,
                name,
                size,
                files,
                mtime_min,
                mtime_max,
            })
        })
        .collect();

    result_groups.sort_by(|a, b| {
        b.size
            .cmp(&a.size)
            .then_with(|| b.files.len().cmp(&a.files.len()))
            .then_with(|| a.name.cmp(&b.name))
    });
    for (index, group) in result_groups.iter_mut().enumerate() {
        group.id = index;
    }

    let duplicate_files = result_groups.iter().map(|group| group.files.len()).sum();
    let reclaimable = result_groups
        .iter()
        .map(|group| group.size.saturating_mul(group.files.len().saturating_sub(1) as u64))
        .sum();
    let stats = ScanStats {
        scanned,
        total,
        duplicate_files,
        groups: result_groups.len(),
        reclaimable,
        elapsed_ms: started.elapsed().as_millis(),
        fallback_roots,
        skipped,
    };

    Ok(DupScan {
        roots,
        groups: result_groups,
        stats,
    })
}

#[allow(clippy::too_many_arguments)]
fn scan_walk_root(
    root: &RootSpec,
    root_index: usize,
    roots: &[RootSpec],
    same_mtime: bool,
    cancel: &AtomicBool,
    seen_paths: &mut HashSet<String>,
    groups: &mut HashMap<(String, u64, Option<i64>), Vec<DupFile>>,
    scanned: &mut u64,
    total: &mut u64,
    skipped: &mut u64,
) -> Result<(), String> {
    let files = fsops::list_files(Path::new(&root.raw), true)?;
    *total = total.saturating_add(files.len() as u64);
    for path in files {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let path_text = path.to_string_lossy().to_string();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            *skipped = skipped.saturating_add(1);
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let name = path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        let modified = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64);
        let created = meta
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64);
        insert_scan_file(
            path_text,
            name,
            meta.len(),
            created,
            modified,
            roots,
            root_index,
            same_mtime,
            seen_paths,
            groups,
            scanned,
            skipped,
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderSort {
    CountDesc,
    ReclaimDesc,
    LatestDesc,
}

impl FolderSort {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::ReclaimDesc,
            2 => Self::LatestDesc,
            _ => Self::CountDesc,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DupState {
    pub roots: Vec<RootSpec>,
    pub groups: Vec<DupGroup>,
    pub selected: Vec<Vec<bool>>,
    pub manual: Vec<bool>,
    pub disk_order: Vec<String>,
    pub keep_rule: KeepRule,
    pub sort_mode: SortMode,
    pub view: ViewMode,
    pub folder_sort: FolderSort,
    pub folder_merge: bool,
    pub same_mtime: bool,
    pub stats: ScanStats,
}

impl DupState {
    pub fn new(scan: DupScan, keep_rule: KeepRule, disk_order: Vec<String>) -> Self {
        let mut state = Self {
            roots: scan.roots,
            groups: scan.groups,
            selected: Vec::new(),
            manual: Vec::new(),
            disk_order,
            keep_rule,
            sort_mode: SortMode::SizeDesc,
            view: ViewMode::Disk,
            folder_sort: FolderSort::CountDesc,
            folder_merge: true,
            same_mtime: false,
            stats: scan.stats,
        };
        state.ensure_disks();
        state.selected = state
            .groups
            .iter()
            .map(|group| vec![false; group.files.len()])
            .collect();
        state.manual = vec![false; state.groups.len()];
        state.recompute_all_auto();
        state
    }

    fn ensure_disks(&mut self) {
        let mut seen: HashSet<String> = self
            .disk_order
            .iter()
            .map(|disk| disk.to_lowercase())
            .collect();
        for root in &self.roots {
            if seen.insert(root.disk.to_lowercase()) {
                self.disk_order.push(root.disk.clone());
            }
        }
        for group in &self.groups {
            for file in &group.files {
                if seen.insert(file.disk.to_lowercase()) {
                    self.disk_order.push(file.disk.clone());
                }
            }
        }
    }

    pub fn disk_rank(&self, disk: &str) -> usize {
        self.disk_order
            .iter()
            .position(|item| item.eq_ignore_ascii_case(disk))
            .unwrap_or(usize::MAX)
    }

    fn cmp_files_for_keep(&self, a: &DupFile, b: &DupFile) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let rank = self.disk_rank(&a.disk).cmp(&self.disk_rank(&b.disk));
        if rank != Ordering::Equal {
            return rank;
        }
        let rule_cmp = match self.keep_rule {
            KeepRule::ShortPath => a
                .depth
                .cmp(&b.depth)
                .then_with(|| a.path.chars().count().cmp(&b.path.chars().count())),
            KeepRule::LongPath => b
                .depth
                .cmp(&a.depth)
                .then_with(|| b.path.chars().count().cmp(&a.path.chars().count())),
            KeepRule::Oldest => {
                let a_time = a.modified.unwrap_or(i64::MAX);
                let b_time = b.modified.unwrap_or(i64::MAX);
                a_time.cmp(&b_time)
            }
            KeepRule::Newest => match (a.modified, b.modified) {
                (Some(a_time), Some(b_time)) => b_time.cmp(&a_time),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            },
        };
        if rule_cmp != Ordering::Equal {
            return rule_cmp;
        }
        a.root_index
            .cmp(&b.root_index)
            .then_with(|| a.path.to_lowercase().cmp(&b.path.to_lowercase()))
    }

    pub fn keep_index(&self, group_index: usize) -> usize {
        let Some(group) = self.groups.get(group_index) else {
            return 0;
        };
        group
            .files
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| self.cmp_files_for_keep(a, b))
            .map(|(index, _)| index)
            .unwrap_or(0)
    }

    pub fn display_order(&self, group_index: usize) -> Vec<usize> {
        let Some(group) = self.groups.get(group_index) else {
            return Vec::new();
        };
        let mut order: Vec<usize> = (0..group.files.len()).collect();
        let selected = &self.selected[group_index];
        order.sort_by(|a, b| {
            selected[*a].cmp(&selected[*b]).then_with(|| {
                self.cmp_files_for_keep(&group.files[*a], &group.files[*b])
            })
        });
        order
    }

    pub fn primary_keep(&self, group_index: usize) -> usize {
        if self.groups.get(group_index).is_none() {
            return 0;
        }
        let selected = &self.selected[group_index];
        self.display_order(group_index)
            .into_iter()
            .find(|index| !selected[*index])
            .unwrap_or_else(|| self.keep_index(group_index))
    }

    fn recompute_group_auto(&mut self, group_index: usize) {
        if self.groups.get(group_index).is_none() {
            return;
        }
        let keep = self.keep_index(group_index);
        let selected = self.selected.get_mut(group_index).expect("selection exists");
        selected.fill(true);
        if keep < selected.len() {
            selected[keep] = false;
        }
    }

    pub fn recompute_all_auto(&mut self) {
        for index in 0..self.groups.len() {
            if !self.manual.get(index).copied().unwrap_or(false) {
                self.recompute_group_auto(index);
            }
        }
    }

    pub fn set_keep_rule(&mut self, rule: KeepRule) {
        self.keep_rule = rule;
        self.recompute_all_auto();
    }

    pub fn set_disk_order(&mut self, order: Vec<String>) {
        self.disk_order = order;
        self.ensure_disks();
        self.recompute_all_auto();
    }

    pub fn smart_select_all(&mut self) {
        self.manual.fill(false);
        self.recompute_all_auto();
    }

    /// 本次扫描的“保留盘”快捷勾选：包含该磁盘的重复组，保留该盘文件，
    /// 勾选其他磁盘上的文件。返回 (涉及组数, 被勾选文件数)。
    pub fn select_keep_disk(&mut self, disk: &str) -> Result<(usize, usize), String> {
        if disk.trim().is_empty() {
            return Err("请先选择要保留的磁盘".to_string());
        }
        let mut groups = 0usize;
        let mut files = 0usize;
        for group_index in 0..self.groups.len() {
            let group = &self.groups[group_index];
            if !group.files.iter().any(|file| file.disk.eq_ignore_ascii_case(disk)) {
                continue;
            }
            if !group.files.iter().any(|file| !file.disk.eq_ignore_ascii_case(disk)) {
                continue;
            }
            groups += 1;
            for file_index in 0..group.files.len() {
                let checked = !group.files[file_index].disk.eq_ignore_ascii_case(disk);
                if checked {
                    files += 1;
                }
                if self.selected[group_index][file_index] != checked {
                    self.selected[group_index][file_index] = checked;
                }
            }
            if let Some(manual) = self.manual.get_mut(group_index) {
                *manual = true;
            }
        }
        if groups == 0 {
            return Err(format!("本次结果里没有包含 {disk} 且跨磁盘的重复组"));
        }
        Ok((groups, files))
    }

    pub fn clear_all(&mut self) {
        for selected in &mut self.selected {
            selected.fill(false);
        }
        self.manual.fill(false);
    }

    pub fn select_all_cleanable(&mut self) {
        for group_index in 0..self.groups.len() {
            let keep = self
                .display_order(group_index)
                .into_iter()
                .find(|index| !self.selected[group_index][*index])
                .unwrap_or_else(|| self.keep_index(group_index));
            if let Some(selected) = self.selected.get_mut(group_index) {
                selected.fill(true);
                if keep < selected.len() {
                    selected[keep] = false;
                }
            }
        }
    }

    pub fn toggle_file(&mut self, group_index: usize, file_index: usize, checked: bool) -> Result<(), String> {
        let Some(selected) = self.selected.get_mut(group_index) else {
            return Err("重复组不存在".to_string());
        };
        if file_index >= selected.len() {
            return Err("文件行不存在".to_string());
        }
        if checked {
            if selected[file_index] {
                return Ok(());
            }
            if selected.iter().filter(|value| !**value).count() <= 1 {
                return Err("每组至少保留一份，请先取消另一份".to_string());
            }
            selected[file_index] = true;
        } else {
            selected[file_index] = false;
        }
        if let Some(manual) = self.manual.get_mut(group_index) {
            *manual = true;
        }
        Ok(())
    }

    pub fn set_group_selected(&mut self, group_index: usize, checked: bool) -> Result<(), String> {
        let fallback_keep = self.keep_index(group_index);
        let Some(selected) = self.selected.get_mut(group_index) else {
            return Err("重复组不存在".to_string());
        };
        if checked {
            let keep = selected
                .iter()
                .position(|value| !*value)
                .unwrap_or(fallback_keep);
            selected.fill(true);
            if keep < selected.len() {
                selected[keep] = false;
            }
        } else {
            selected.fill(false);
        }
        if let Some(manual) = self.manual.get_mut(group_index) {
            *manual = true;
        }
        Ok(())
    }

    pub fn set_keep(&mut self, group_index: usize, file_index: usize) -> Result<(), String> {
        let Some(selected) = self.selected.get_mut(group_index) else {
            return Err("重复组不存在".to_string());
        };
        if file_index >= selected.len() {
            return Err("文件行不存在".to_string());
        }
        selected.fill(true);
        selected[file_index] = false;
        if let Some(manual) = self.manual.get_mut(group_index) {
            *manual = true;
        }
        Ok(())
    }

    /// 文件夹行 / 文件夹头的勾选：只勾选该目录内的文件，并保证每组至少留一份。
    pub fn set_paths_selected(&mut self, paths: &[String], checked: bool) -> Result<usize, String> {
        let path_set: HashSet<String> = paths.iter().map(|path| path.to_lowercase()).collect();
        let mut changed = 0usize;
        for group_index in 0..self.groups.len() {
            let mut touched = false;
            for file_index in 0..self.groups[group_index].files.len() {
                let folder = self.groups[group_index].files[file_index]
                    .folder_path()
                    .to_lowercase();
                if !path_set.contains(&folder) {
                    continue;
                }
                if checked {
                    if !self.selected[group_index][file_index] {
                        if self.selected[group_index]
                            .iter()
                            .filter(|value| !**value)
                            .count()
                            <= 1
                        {
                            continue;
                        }
                        self.selected[group_index][file_index] = true;
                        changed += 1;
                        touched = true;
                    }
                } else if self.selected[group_index][file_index] {
                    self.selected[group_index][file_index] = false;
                    changed += 1;
                    touched = true;
                }
            }
            if touched {
                if let Some(manual) = self.manual.get_mut(group_index) {
                    *manual = true;
                }
            }
        }
        if changed == 0 && checked {
            return Err("这些文件夹里没有可继续勾选的文件".to_string());
        }
        Ok(changed)
    }

    /// 清理成功后从结果里移除文件；不足两份的组直接消失。
    pub fn remove_paths(&mut self, paths: &HashSet<String>) {
        let mut new_groups = Vec::new();
        let mut new_selected = Vec::new();
        let mut new_manual = Vec::new();
        for (group_index, group) in self.groups.iter().enumerate() {
            let mut files = Vec::new();
            let mut selected = Vec::new();
            for (file_index, file) in group.files.iter().enumerate() {
                if paths.contains(&file.path.to_lowercase()) {
                    continue;
                }
                files.push(file.clone());
                selected.push(self.selected[group_index][file_index]);
            }
            if files.len() < 2 {
                continue;
            }
            if selected.iter().all(|value| *value) {
                if let Some(first) = selected.first_mut() {
                    *first = false;
                }
            }
            let mtime_min = files.iter().filter_map(|file| file.modified).min();
            let mtime_max = files.iter().filter_map(|file| file.modified).max();
            new_groups.push(DupGroup {
                id: new_groups.len(),
                name: group.name.clone(),
                size: group.size,
                files,
                mtime_min,
                mtime_max,
            });
            new_selected.push(selected);
            new_manual.push(self.manual[group_index]);
        }
        self.groups = new_groups;
        self.selected = new_selected;
        self.manual = new_manual;
        self.refresh_stats();
    }

    pub fn refresh_stats(&mut self) {
        self.stats.groups = self.groups.len();
        self.stats.duplicate_files = self.groups.iter().map(|group| group.files.len()).sum();
        self.stats.reclaimable = self
            .groups
            .iter()
            .map(|group| group.size.saturating_mul(group.files.len().saturating_sub(1) as u64))
            .sum();
    }

    pub fn folder_paths_for_row(&self, index: usize) -> Vec<String> {
        self.build_folder_rows(self.folder_merge, self.folder_sort)
            .into_iter()
            .nth(index)
            .map(|row| row.paths)
            .unwrap_or_default()
    }

    pub fn group_checked(&self, group_index: usize) -> bool {
        let Some(selected) = self.selected.get(group_index) else {
            return false;
        };
        selected.iter().filter(|value| **value).count() + 1 == selected.len()
            && selected.iter().filter(|value| !**value).count() == 1
    }

    pub fn group_partial(&self, group_index: usize) -> bool {
        let Some(selected) = self.selected.get(group_index) else {
            return false;
        };
        selected.iter().any(|value| *value) && !self.group_checked(group_index)
    }

    pub fn selected_count(&self) -> usize {
        self.selected
            .iter()
            .map(|selected| selected.iter().filter(|value| **value).count())
            .sum()
    }

    pub fn selected_size(&self) -> u64 {
        self.groups
            .iter()
            .enumerate()
            .map(|(group_index, group)| {
                group
                    .files
                    .iter()
                    .enumerate()
                    .filter(|(file_index, _)| self.selected[group_index][*file_index])
                    .map(|(_, file)| file.size)
                    .sum::<u64>()
            })
            .sum()
    }

    pub fn selected_paths(&self) -> Vec<String> {
        let mut paths = Vec::new();
        for (group_index, group) in self.groups.iter().enumerate() {
            for (file_index, file) in group.files.iter().enumerate() {
                if self.selected[group_index][file_index] {
                    paths.push(file.path.clone());
                }
            }
        }
        paths
    }

    pub fn group_sort_cmp(&self, a: &DupGroup, b: &DupGroup) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let primary = match self.sort_mode {
            SortMode::SizeDesc => b.size.cmp(&a.size),
            SortMode::ReclaimDesc => {
                let a_reclaim = a.size.saturating_mul(a.files.len().saturating_sub(1) as u64);
                let b_reclaim = b.size.saturating_mul(b.files.len().saturating_sub(1) as u64);
                b_reclaim.cmp(&a_reclaim)
            }
            SortMode::CopiesDesc => b.files.len().cmp(&a.files.len()),
            SortMode::MtimeGapDesc => b.mtime_gap().cmp(&a.mtime_gap()),
        };
        if primary != Ordering::Equal {
            return primary;
        }
        b.size
            .cmp(&a.size)
            .then_with(|| b.files.len().cmp(&a.files.len()))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    }

    pub fn format_group_subtitle(&self, group_index: usize) -> String {
        let Some(group) = self.groups.get(group_index) else {
            return String::new();
        };
        let text = format!(
            "{} 份 / {} 个盘",
            group.files.len(),
            group.disk_count()
        );
        text
    }

    pub fn format_keep(&self, group_index: usize, file_index: usize) -> bool {
        self.selected
            .get(group_index)
            .and_then(|selected| selected.get(file_index))
            .map(|value| !*value)
            .unwrap_or(false)
    }

    pub fn file_status(&self, group_index: usize, file_index: usize) -> String {
        if !self.selected[group_index][file_index] {
            if self.primary_keep(group_index) == file_index {
                "保留（首选）".to_string()
            } else {
                "保留".to_string()
            }
        } else {
            "可清理".to_string()
        }
    }
}

pub fn format_gap(seconds: i64) -> String {
    if seconds >= 86_400 {
        format!("{} 天", seconds / 86_400)
    } else if seconds >= 3_600 {
        format!("{} 小时", seconds / 3_600)
    } else if seconds >= 60 {
        format!("{} 分钟", seconds / 60)
    } else {
        format!("{} 秒", seconds.max(0))
    }
}

#[derive(Clone, Debug)]
pub struct DupRowData {
    pub level: i32,
    pub group_id: i32,
    pub file_index: i32,
    pub title: String,
    pub subtitle: String,
    pub path: String,
    pub disk: String,
    pub size: String,
    pub mtime: String,
    pub status: String,
    pub checked: bool,
    pub partial: bool,
    pub keep: bool,
    pub size_bytes: u64,
}

impl DupState {
    pub fn build_rows(
        &self,
        view: ViewMode,
        disk_filter: Option<&str>,
        only_cross: bool,
    ) -> Vec<DupRowData> {
        match view {
            ViewMode::Disk => self.build_disk_rows(disk_filter, only_cross),
            ViewMode::Group => self.build_group_rows(disk_filter, only_cross),
            ViewMode::Folder => Vec::new(),
        }
    }

    fn filtered_group_indices(&self, only_cross: bool, disk_filter: Option<&str>) -> Vec<usize> {
        let mut indices: Vec<usize> = self
            .groups
            .iter()
            .enumerate()
            .filter(|(_, group)| {
                if only_cross && !group.cross_disk() {
                    return false;
                }
                if let Some(disk) = disk_filter {
                    if !disk.is_empty() && !group.files.iter().any(|file| file.disk.eq_ignore_ascii_case(disk)) {
                        return false;
                    }
                }
                true
            })
            .map(|(index, _)| index)
            .collect();
        indices.sort_by(|a, b| self.group_sort_cmp(&self.groups[*a], &self.groups[*b]));
        indices
    }

    fn group_row(&self, group_index: usize, disk: Option<&str>) -> DupRowData {
        let group = &self.groups[group_index];
        let subtitle = if let Some(disk) = disk {
            let count = group.files.iter().filter(|file| file.disk.eq_ignore_ascii_case(disk)).count();
            format!("本盘 {} 份 / 全组 {} 份", count, group.files.len())
        } else {
            self.format_group_subtitle(group_index)
        };
        DupRowData {
            level: 1,
            group_id: group_index as i32,
            file_index: -1,
            title: group.name.clone(),
            subtitle,
            path: String::new(),
            disk: disk.unwrap_or("").to_string(),
            size: changes::format_bytes(group.size),
            mtime: String::new(),
            status: format!(
                "{} / {}",
                self.selected[group_index].iter().filter(|value| **value).count(),
                group.files.len().saturating_sub(1)
            ),
            checked: self.group_checked(group_index),
            partial: self.group_partial(group_index),
            keep: false,
            size_bytes: group.size,
        }
    }

    fn file_row(&self, group_index: usize, file_index: usize) -> DupRowData {
        let file = &self.groups[group_index].files[file_index];
        DupRowData {
            level: 2,
            group_id: group_index as i32,
            file_index: file_index as i32,
            title: file.name.clone(),
            subtitle: String::new(),
            path: file.path.clone(),
            disk: file.disk.clone(),
            size: changes::format_bytes(file.size),
            mtime: changes::format_ts(file.modified),
            status: self.file_status(group_index, file_index),
            checked: self.selected[group_index][file_index],
            partial: false,
            keep: self.format_keep(group_index, file_index),
            size_bytes: file.size,
        }
    }

    fn build_group_rows(&self, disk_filter: Option<&str>, only_cross: bool) -> Vec<DupRowData> {
        let mut rows = Vec::new();
        for group_index in self.filtered_group_indices(only_cross, disk_filter) {
            rows.push(self.group_row(group_index, None));
            for file_index in self.display_order(group_index) {
                if let Some(disk) = disk_filter {
                    if !disk.is_empty() && !self.groups[group_index].files[file_index].disk.eq_ignore_ascii_case(disk) {
                        continue;
                    }
                }
                rows.push(self.file_row(group_index, file_index));
            }
        }
        rows
    }

    fn build_disk_rows(&self, disk_filter: Option<&str>, only_cross: bool) -> Vec<DupRowData> {
        let mut rows = Vec::new();
        for disk in &self.disk_order {
            if let Some(filter) = disk_filter {
                if !filter.is_empty() && !disk.eq_ignore_ascii_case(filter) {
                    continue;
                }
            }
            let group_indices: Vec<usize> = self
                .filtered_group_indices(only_cross, Some(disk))
                .into_iter()
                .collect();
            if group_indices.is_empty() {
                continue;
            }
            let file_count: usize = group_indices
                .iter()
                .map(|index| {
                    self.groups[*index]
                        .files
                        .iter()
                        .filter(|file| file.disk.eq_ignore_ascii_case(disk))
                        .count()
                })
                .sum();
            let reclaim: u64 = group_indices
                .iter()
                .map(|index| {
                    let group = &self.groups[*index];
                    group
                        .files
                        .iter()
                        .enumerate()
                        .filter(|(file_index, file)| {
                            file.disk.eq_ignore_ascii_case(disk) && self.selected[*index][*file_index]
                        })
                        .map(|(_, file)| file.size)
                        .sum::<u64>()
                })
                .sum();
            rows.push(DupRowData {
                level: 0,
                group_id: -1,
                file_index: -1,
                title: disk.clone(),
                subtitle: format!(
                    "{} 组 / {} 个重复文件 · 可释放 {}",
                    group_indices.len(),
                    file_count,
                    changes::format_bytes(reclaim)
                ),
                path: String::new(),
                disk: disk.clone(),
                size: String::new(),
                mtime: String::new(),
                status: String::new(),
                checked: false,
                partial: false,
                keep: false,
                size_bytes: 0,
            });
            for group_index in group_indices {
                rows.push(self.group_row(group_index, Some(disk)));
                for file_index in self.display_order(group_index) {
                    if self.groups[group_index].files[file_index].disk.eq_ignore_ascii_case(disk) {
                        rows.push(self.file_row(group_index, file_index));
                    }
                }
            }
        }
        rows
    }
}

#[derive(Clone, Debug)]
pub struct DupFolderData {
    pub header: bool,
    pub title: String,
    pub path: String,
    pub rel_dir: String,
    pub disk_summary: String,
    pub dup_count: usize,
    pub group_count: usize,
    pub selected_count: usize,
    pub reclaim: u64,
    pub latest: String,
    pub time_gap: bool,
    pub checked: bool,
    pub partial: bool,
    pub paths: Vec<String>,
}

struct FolderAgg {
    path: String,
    rel_dir: String,
    files: Vec<(usize, usize)>,
    groups: HashSet<usize>,
    latest: Option<i64>,
    time_gap: bool,
}

impl DupState {
    pub fn build_folder_rows(&self, merge: bool, sort: FolderSort) -> Vec<DupFolderData> {
        let mut map: HashMap<String, FolderAgg> = HashMap::new();
        for (group_index, group) in self.groups.iter().enumerate() {
            for (file_index, file) in group.files.iter().enumerate() {
                let folder = file.folder_path();
                let key = folder.to_lowercase();
                let entry = map.entry(key).or_insert_with(|| FolderAgg {
                    path: folder.clone(),
                    rel_dir: file.rel_dir.clone(),
                    files: Vec::new(),
                    groups: HashSet::new(),
                    latest: None,
                    time_gap: false,
                });
                entry.files.push((group_index, file_index));
                entry.groups.insert(group_index);
                if let Some(modified) = file.modified {
                    entry.latest = Some(entry.latest.map_or(modified, |current| current.max(modified)));
                }
                entry.time_gap |= group.mtime_gap() > 2;
            }
        }

        let mut locations: Vec<FolderAgg> = map.into_values().collect();
        if merge {
            let mut by_rel: HashMap<String, Vec<FolderAgg>> = HashMap::new();
            for location in locations {
                by_rel
                    .entry(location.rel_dir.to_lowercase())
                    .or_default()
                    .push(location);
            }

            let mut sections: Vec<(DupFolderData, Option<i64>, Vec<DupFolderData>)> = Vec::new();
            for (_, mut group) in by_rel {
                group.sort_by(|a, b| {
                    folder_location_count(&self.selected, b)
                        .cmp(&folder_location_count(&self.selected, a))
                        .then_with(|| a.path.cmp(&b.path))
                });
                let paths: Vec<String> = group.iter().map(|item| item.path.clone()).collect();
                let path_set: HashSet<String> = paths.iter().map(|path| path.to_lowercase()).collect();
                let rel_dir = group
                    .first()
                    .map(|item| item.rel_dir.clone())
                    .unwrap_or_default();
                let stats = folder_stats(self, &path_set);
                let header = DupFolderData {
                    header: true,
                    title: if rel_dir.is_empty() {
                        "(根目录)".to_string()
                    } else {
                        rel_dir.clone()
                    },
                    path: rel_dir.clone(),
                    rel_dir: rel_dir.clone(),
                    disk_summary: format!("{} 个位置", group.len()),
                    dup_count: stats.0,
                    group_count: stats.4,
                    selected_count: stats.1,
                    reclaim: stats.2,
                    latest: changes::format_ts(stats.5),
                    time_gap: stats.6,
                    checked: stats.3 > 0 && stats.1 == stats.3,
                    partial: stats.1 > 0 && stats.1 < stats.3,
                    paths,
                };
                let location_rows: Vec<DupFolderData> = group
                    .into_iter()
                    .map(|item| {
                        let path_set: HashSet<String> =
                            std::iter::once(item.path.to_lowercase()).collect();
                        let stats = folder_stats(self, &path_set);
                        let disk = item
                            .files
                            .first()
                            .and_then(|(group_index, file_index)| {
                                self.groups
                                    .get(*group_index)
                                    .and_then(|group| group.files.get(*file_index))
                                    .map(|file| file.disk.clone())
                            })
                            .unwrap_or_default();
                        DupFolderData {
                            header: false,
                            title: item.path.clone(),
                            path: item.path.clone(),
                            rel_dir: item.rel_dir.clone(),
                            disk_summary: disk,
                            dup_count: stats.0,
                            group_count: stats.4,
                            selected_count: stats.1,
                            reclaim: stats.2,
                            latest: changes::format_ts(stats.5),
                            time_gap: stats.6,
                            checked: stats.3 > 0 && stats.1 == stats.3,
                            partial: stats.1 > 0 && stats.1 < stats.3,
                            paths: vec![item.path.clone()],
                        }
                    })
                    .collect();
                sections.push((header, stats.5, location_rows));
            }

            sections.sort_by(|a, b| match sort {
                FolderSort::CountDesc => b.0.dup_count.cmp(&a.0.dup_count),
                FolderSort::ReclaimDesc => b.0.reclaim.cmp(&a.0.reclaim),
                FolderSort::LatestDesc => b.1.cmp(&a.1),
            });

            let mut rows = Vec::new();
            for (header, _, locations) in sections {
                rows.push(header);
                rows.extend(locations);
            }
            rows
        } else {
            locations.sort_by(|a, b| match sort {
                FolderSort::CountDesc => folder_location_count(&self.selected, b)
                    .cmp(&folder_location_count(&self.selected, a)),
                FolderSort::ReclaimDesc => folder_reclaim(self, b).cmp(&folder_reclaim(self, a)),
                FolderSort::LatestDesc => b.latest.cmp(&a.latest),
            });
            locations
                .into_iter()
                .map(|item| {
                    let path_set: HashSet<String> =
                        std::iter::once(item.path.to_lowercase()).collect();
                    let stats = folder_stats(self, &path_set);
                    let disk = item
                        .files
                        .first()
                        .and_then(|(group_index, file_index)| {
                            self.groups
                                .get(*group_index)
                                .and_then(|group| group.files.get(*file_index))
                                .map(|file| file.disk.clone())
                        })
                        .unwrap_or_default();
                    DupFolderData {
                        header: false,
                        title: item.path.clone(),
                        path: item.path.clone(),
                        rel_dir: item.rel_dir.clone(),
                        disk_summary: disk,
                        dup_count: stats.0,
                        group_count: stats.4,
                        selected_count: stats.1,
                        reclaim: stats.2,
                        latest: changes::format_ts(stats.5),
                        time_gap: stats.6,
                        checked: stats.3 > 0 && stats.1 == stats.3,
                        partial: stats.1 > 0 && stats.1 < stats.3,
                        paths: vec![item.path.clone()],
                    }
                })
                .collect()
        }
    }
}

/// (重复文件数, 已选数, 已选大小, 最多可选数, 组数, 最近修改, 是否有时间差)
fn folder_stats(state: &DupState, paths: &HashSet<String>) -> (usize, usize, u64, usize, usize, Option<i64>, bool) {
    let mut dup_count = 0usize;
    let mut selected_count = 0usize;
    let mut reclaim = 0u64;
    let mut possible = 0usize;
    let mut groups = HashSet::new();
    let mut latest: Option<i64> = None;
    let mut time_gap = false;

    for (group_index, group) in state.groups.iter().enumerate() {
        let mut count = 0usize;
        let mut selected_in_folder = 0usize;
        for (file_index, file) in group.files.iter().enumerate() {
            if !paths.contains(&file.folder_path().to_lowercase()) {
                continue;
            }
            count += 1;
            if state.selected[group_index][file_index] {
                selected_in_folder += 1;
                reclaim = reclaim.saturating_add(file.size);
            }
            if let Some(modified) = file.modified {
                latest = Some(latest.map_or(modified, |current| current.max(modified)));
            }
        }
        if count == 0 {
            continue;
        }
        dup_count += count;
        selected_count += selected_in_folder;
        groups.insert(group_index);
        possible += if count == group.files.len() {
            count.saturating_sub(1)
        } else {
            count
        };
        time_gap |= group.mtime_gap() > 2;
    }

    (dup_count, selected_count, reclaim, possible, groups.len(), latest, time_gap)
}

fn folder_location_count(selected: &[Vec<bool>], item: &FolderAgg) -> usize {
    item.files
        .iter()
        .filter(|(group_index, file_index)| selected[*group_index][*file_index])
        .count()
}

fn folder_reclaim(state: &DupState, item: &FolderAgg) -> u64 {
    item.files
        .iter()
        .filter(|(group_index, file_index)| state.selected[*group_index][*file_index])
        .map(|(group_index, file_index)| state.groups[*group_index].files[*file_index].size)
        .sum()
}

pub fn move_target(dest: &Path, file: &DupFile) -> PathBuf {
    let disk = sanitize_component(&file.disk);
    let mut target = dest.join(disk);
    if !file.rel_dir.is_empty() {
        target = target.join(&file.rel_dir);
    }
    target.join(&file.name)
}

fn sanitize_component(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch == ':' || ch == '\\' || ch == '/' || ch == '*' || ch == '?' || ch == '"' || ch == '<' || ch == '>' || ch == '|' {
            out.push('_');
        } else if ch != '\0' {
            out.push(ch);
        }
    }
    out.trim_matches('_').to_string()
}

