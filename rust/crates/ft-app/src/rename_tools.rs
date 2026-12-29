//! ⑥ 序号重命名 / ⑦ 文件名处理（序号命名 + 删除/添加/替换）的计划生成。
//!
//! 与 Python 的 `build_seq_plan` / `build_trim_plan` / `build_add_plan` /
//! `build_replace_plan` 一一对应；执行统一走 `fsops::apply_two_phase`。

use std::fs;
use std::path::{Path, PathBuf};

use crate::fsops::{self, Change};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeqMode {
    /// 全部改成序号：`001.ext`（文件夹用纯 `001`）
    All,
    /// 原文件名前加序号：`001-原名.ext`
    Prefix,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimMode {
    Delete,
    Add,
    Replace,
}

#[derive(Debug, Clone, Default)]
pub struct TrimOptions {
    /// 起始位置（1 起；删除或添加文字且 `from_end` 时表示从末尾数第几位）
    pub start: i64,
    /// 删除个数
    pub count: usize,
    pub from_end: bool,
    pub include_ext: bool,
    /// 添加文字时：true = 加在名称后
    pub add_at_end: bool,
    /// 添加的文字 / 替换的查找文字
    pub text: String,
    /// 替换为（留空表示删除）
    pub replacement: String,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub changes: Vec<Change>,
    pub skipped: Vec<(PathBuf, String)>,
}

impl Plan {
    fn skip(&mut self, path: &Path, reason: impl Into<String>) {
        self.skipped.push((path.to_path_buf(), reason.into()));
    }
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(0) | None => (name, ""),
        Some(pos) => (&name[..pos], &name[pos..]),
    }
}

fn collect(root: &Path, recursive: bool, folders_only: bool) -> Result<Vec<PathBuf>, String> {
    if folders_only {
        fsops::list_subdirs(root)
    } else {
        fsops::list_files(root, recursive)
    }
}

fn dedup_sorted(mut items: Vec<PathBuf>) -> Vec<PathBuf> {
    items.sort_by(|a, b| {
        fsops::natural_cmp(&a.to_string_lossy(), &b.to_string_lossy())
    });
    items.dedup();
    items
}

/// 合并已有列表与新增展开结果，整体自然排序并去重（增量添加用）。
pub fn merge_sorted(existing: Vec<PathBuf>, added: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut merged = existing;
    merged.extend(added);
    dedup_sorted(merged)
}

/// 列表模式收集文件：文件直接收；文件夹按 `recursive` 递归或只取当前层。
/// 去重后按自然排序（与 Python `collect_files` 一致）。
pub fn collect_files(paths: &[PathBuf], recursive: bool) -> Vec<PathBuf> {
    let mut items: Vec<PathBuf> = Vec::new();
    for path in paths {
        if path.is_file() {
            items.push(path.clone());
        } else if path.is_dir() {
            if let Ok(list) = fsops::list_files(path, recursive) {
                items.extend(list);
            }
        }
    }
    dedup_sorted(items)
}

/// 按模式把原始输入展开成最终待处理项：
/// - `dirs_only`：只收文件夹本身及直接子文件夹（忽略文件）；
/// - 否则：收文件，`recursive` 决定文件夹是否递归到子目录。
/// 文件名处理页在「添加/切换遍历选项」时调用，让列表直接显示实际要改名的对象。
pub fn expand_items(paths: &[PathBuf], dirs_only: bool, recursive: bool) -> Vec<PathBuf> {
    expand_items_with_progress(paths, dirs_only, recursive, &mut |_, _| {})
}

/// 同 [`expand_items`]，但每检查一个目录项就回调一次 `(已检查项数, 已收集项数)`，
/// 供界面显示读取进度（仅文件夹模式下 `已收集项数` 即已发现的文件夹数）。
pub fn expand_items_with_progress(
    paths: &[PathBuf],
    dirs_only: bool,
    recursive: bool,
    progress: &mut dyn FnMut(usize, usize),
) -> Vec<PathBuf> {
    let mut items: Vec<PathBuf> = Vec::new();
    let mut checked = 0usize;
    let mut found = 0usize;
    if dirs_only {
        for path in paths {
            checked += 1;
            if !path.is_dir() {
                progress(checked, found);
                continue;
            }
            items.push(path.clone());
            found += 1;
            progress(checked, found);
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    checked += 1;
                    // `file_type()` 直接取目录枚举返回的属性，不额外 stat，也不跟随符号链接；
                    // 非目录项直接跳过，不再为文件构造 PathBuf。
                    if entry
                        .file_type()
                        .map(|kind| kind.is_dir())
                        .unwrap_or(false)
                    {
                        items.push(entry.path());
                        found += 1;
                    }
                    progress(checked, found);
                }
            }
        }
    } else {
        for path in paths {
            checked += 1;
            if path.is_file() {
                items.push(path.clone());
                found += 1;
                progress(checked, found);
            } else if path.is_dir() {
                let mut stack = vec![path.clone()];
                while let Some(dir) = stack.pop() {
                    let Ok(entries) = fs::read_dir(&dir) else {
                        progress(checked, found);
                        continue;
                    };
                    for entry in entries.flatten() {
                        checked += 1;
                        let sub = entry.path();
                        let Ok(meta) = fs::symlink_metadata(&sub) else {
                            progress(checked, found);
                            continue;
                        };
                        if meta.file_type().is_dir() {
                            if recursive {
                                stack.push(sub);
                            }
                        } else if meta.file_type().is_file() {
                            items.push(sub);
                            found += 1;
                        }
                        progress(checked, found);
                    }
                }
            } else {
                progress(checked, found);
            }
        }
    }
    dedup_sorted(items)
}

/// 仅文件夹模式：收集拖入的文件夹本身 + 其直接子文件夹（只一层），文件忽略。
pub fn collect_dirs(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut items: Vec<PathBuf> = Vec::new();
    for path in paths {
        if !path.is_dir() {
            continue;
        }
        items.push(path.clone());
        if let Ok(subs) = fsops::list_subdirs(path) {
            items.extend(subs);
        }
    }
    dedup_sorted(items)
}

/// 对给定的项目列表生成序号计划（顺序即列表顺序，调用方负责自然排序）。
///
/// 全部改序号时文件保留扩展名、文件夹用纯序号；前加序号统一 `001-原名`。
/// 新旧名相同的只跳过、不占序号之外的特殊处理——序号仍然照常递增。
pub fn plan_seq_items(items: &[PathBuf], mode: SeqMode, width: usize, start: i64) -> Plan {
    let width = width.clamp(1, 10);
    let mut seq = start.max(1);
    let mut plan = Plan::default();
    for path in items {
        let Some(name) = path.file_name().map(|value| value.to_string_lossy().to_string()) else {
            plan.skip(path, "文件名无效");
            continue;
        };
        let is_dir = path.is_dir();
        let new_name = match mode {
            SeqMode::All => {
                if is_dir {
                    format!("{seq:0width$}")
                } else {
                    let (_, ext) = split_ext(&name);
                    format!("{seq:0width$}{ext}")
                }
            }
            SeqMode::Prefix => format!("{seq:0width$}-{name}"),
        };
        seq += 1;
        let new = path.with_file_name(new_name);
        if new == *path {
            plan.skip(path, "新名称与原名相同");
            continue;
        }
        plan.changes.push(Change { old: path.clone(), new });
    }
    plan
}

/// ⑥ 序号重命名计划（源目录入口）。`folders_only` 只处理当前层的子文件夹
/// （不含根目录本身，避免计划执行到一半把父目录改名导致后续路径失效）。
pub fn plan_seq(
    root: &Path,
    recursive: bool,
    folders_only: bool,
    mode: SeqMode,
    width: usize,
    start: i64,
) -> Result<Plan, String> {
    if !root.is_dir() {
        return Err(format!("文件夹不存在或无法访问：{}", root.display()));
    }
    let items = collect(root, recursive, folders_only)?;
    Ok(plan_seq_items(&items, mode, width, start))
}

/// 按位置截掉一段字符（1 起，与 Python `trim_filename` 完全一致）。
pub fn trim_name(name: &str, start: i64, count: usize, from_end: bool) -> String {
    let chars: Vec<char> = name.chars().collect();
    let n = chars.len();
    let start = start.max(1) as usize;
    if count == 0 || start > n {
        return name.to_string();
    }
    let (begin, end) = if from_end {
        let end_pos = n - start + 1; // 删除区间右端（不含）
        let begin = end_pos.saturating_sub(count);
        (begin, end_pos.min(n))
    } else {
        let begin = (start - 1).min(n);
        (begin, (begin + count).min(n))
    };
    if begin >= end {
        return name.to_string();
    }
    let mut result: String = chars[..begin].iter().collect();
    result.extend(chars[end..].iter());
    result
}

/// 在名称第 `pos` 个字符前插入文字（1 起；位置超出长度则追加到末尾）。
pub fn insert_at(name: &str, pos: i64, text: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let index = (pos.max(1) as usize - 1).min(chars.len());
    let mut result: String = chars[..index].iter().collect();
    result.push_str(text);
    result.extend(chars[index..].iter());
    result
}

/// 从末尾数第 `pos` 位插入文字（1 = 末尾追加；超出长度则插到最前面）。
pub fn insert_at_from_end(name: &str, pos: i64, text: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let offset = (pos.max(1) as usize).saturating_sub(1);
    let index = chars.len().saturating_sub(offset);
    let mut result: String = chars[..index].iter().collect();
    result.push_str(text);
    result.extend(chars[index..].iter());
    result
}

/// 对给定项目列表生成删除 / 添加 / 替换计划（⑦）。
pub fn plan_trim_items(items: &[PathBuf], mode: TrimMode, options: &TrimOptions) -> Plan {
    let mut plan = Plan::default();
    for path in items {
        let Some(name) = path.file_name().map(|value| value.to_string_lossy().to_string()) else {
            plan.skip(path, "文件名无效");
            continue;
        };
        let is_dir = path.is_dir();
        let whole_name = is_dir || options.include_ext;
        let (stem, ext) = split_ext(&name);
        let base = if whole_name { name.as_str() } else { stem };
        let new_base = match mode {
            TrimMode::Delete => trim_name(base, options.start, options.count, options.from_end),
            TrimMode::Add => {
                if options.add_at_end {
                    format!("{base}{}", options.text)
                } else if options.from_end {
                    insert_at_from_end(base, options.start, &options.text)
                } else {
                    insert_at(base, options.start, &options.text)
                }
            }
            TrimMode::Replace => base.replace(&options.text, &options.replacement),
        };
        if new_base.is_empty() {
            plan.skip(path, "处理后名称为空");
            continue;
        }
        let new_name = if whole_name {
            new_base
        } else {
            format!("{new_base}{ext}")
        };
        if new_name == name {
            plan.skip(path, "新名称与原名相同");
            continue;
        }
        let new = path.with_file_name(new_name);
        plan.changes.push(Change { old: path.clone(), new });
    }
    plan
}

/// ⑦ 文件名处理计划（源目录入口）。
pub fn plan_trim(
    root: &Path,
    recursive: bool,
    folders_only: bool,
    mode: TrimMode,
    options: &TrimOptions,
) -> Result<Plan, String> {
    if !root.is_dir() {
        return Err(format!("文件夹不存在或无法访问：{}", root.display()));
    }
    if mode == TrimMode::Replace && options.text.is_empty() {
        return Err("请填写要替换的文字。".into());
    }
    if mode == TrimMode::Add && options.text.is_empty() {
        return Err("请填写要添加的文字。".into());
    }
    let items = collect(root, recursive, folders_only)?;
    Ok(plan_trim_items(&items, mode, options))
}

/// 把计划里的前若干条渲染成确认框里的预览文本。
pub fn preview_text(plan: &Plan, limit: usize) -> String {
    let mut lines: Vec<String> = plan
        .changes
        .iter()
        .take(limit)
        .map(|change| {
            format!(
                "{}  ->  {}",
                change.old.file_name().unwrap_or_default().to_string_lossy(),
                change.new.file_name().unwrap_or_default().to_string_lossy()
            )
        })
        .collect();
    if plan.changes.len() > limit {
        lines.push(format!("……（其余 {} 条）", plan.changes.len() - limit));
    }
    if !plan.skipped.is_empty() {
        lines.push(format!("另有 {} 个文件跳过（名称为空/与原名相同）", plan.skipped.len()));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ft-rename-tools-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn trim_starts_at_one() {
        assert_eq!(trim_name("abcdef.txt", 1, 2, false), "cdef.txt");
        assert_eq!(trim_name("abcdef.txt", 2, 2, false), "adef.txt");
        assert_eq!(trim_name("abcdef", 1, 2, true), "abcd");
        assert_eq!(trim_name("abcdef", 2, 2, true), "abcf");
        assert_eq!(trim_name("ab", 1, 9, false), "");
    }

    #[test]
    fn insert_text_starts_at_one_and_appends_past_end() {
        assert_eq!(insert_at("abcdef", 1, "X"), "Xabcdef");
        assert_eq!(insert_at("abcdef", 3, "X"), "abXcdef");
        assert_eq!(insert_at("abcdef", 7, "X"), "abcdefX");
        assert_eq!(insert_at("abcdef", 99, "X"), "abcdefX");
        assert_eq!(insert_at("中文名", 2, "X"), "中X文名");
    }

    #[test]
    fn insert_text_from_end_starts_at_tail() {
        assert_eq!(insert_at_from_end("abcdef", 1, "X"), "abcdefX");
        assert_eq!(insert_at_from_end("abcdef", 2, "X"), "abcdeXf");
        assert_eq!(insert_at_from_end("abcdef", 6, "X"), "aXbcdef");
        assert_eq!(insert_at_from_end("abcdef", 7, "X"), "Xabcdef");
        assert_eq!(insert_at_from_end("abcdef", 99, "X"), "Xabcdef");
        assert_eq!(insert_at_from_end("中文名", 2, "X"), "中文X名");
    }

    #[test]
    fn add_plan_inserts_at_requested_position() {
        let dir = temp_dir("add_pos");
        std::fs::write(dir.join("abcd.txt"), b"x").unwrap();
        let items = vec![dir.join("abcd.txt")];
        let options = TrimOptions {
            start: 2,
            add_at_end: false,
            text: "X".into(),
            ..TrimOptions::default()
        };
        let plan = plan_trim_items(&items, TrimMode::Add, &options);
        assert_eq!(
            plan.changes[0].new.file_name().unwrap().to_string_lossy(),
            "aXbcd.txt"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn add_plan_inserts_from_end_and_keeps_ext() {
        let dir = temp_dir("add_from_end");
        std::fs::write(dir.join("abcd.txt"), b"x").unwrap();
        let items = vec![dir.join("abcd.txt")];
        let options = TrimOptions {
            start: 2,
            from_end: true,
            text: "X".into(),
            ..TrimOptions::default()
        };
        let plan = plan_trim_items(&items, TrimMode::Add, &options);
        assert_eq!(
            plan.changes[0].new.file_name().unwrap().to_string_lossy(),
            "abcXd.txt"
        );

        let options_at_tail = TrimOptions {
            start: 1,
            from_end: true,
            include_ext: true,
            text: "_end".into(),
            ..TrimOptions::default()
        };
        let plan = plan_trim_items(&items, TrimMode::Add, &options_at_tail);
        assert_eq!(
            plan.changes[0].new.file_name().unwrap().to_string_lossy(),
            "abcd.txt_end"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn seq_plan_uses_natural_order_and_zero_padding() {
        let dir = temp_dir("seq");
        for name in ["10.jpg", "9.jpg", "1.jpg"] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        let plan = plan_seq(&dir, false, false, SeqMode::All, 3, 1).unwrap();
        let names: Vec<String> = plan
            .changes
            .iter()
            .map(|change| change.new.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["001.jpg", "002.jpg", "003.jpg"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn trim_plan_reports_empty_names() {
        let dir = temp_dir("trim");
        fs::write(dir.join("a.txt"), b"x").unwrap();
        fs::write(dir.join("b.txt"), b"x").unwrap();
        let options = TrimOptions {
            start: 1,
            count: 1,
            from_end: false,
            include_ext: false,
            add_at_end: false,
            text: String::new(),
            replacement: String::new(),
        };
        let plan = plan_trim(&dir, false, false, TrimMode::Delete, &options).unwrap();
        assert!(plan.changes.is_empty());
        assert_eq!(plan.skipped.len(), 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn expand_items_matches_mode_semantics() {
        let dir = temp_dir("expand_items");
        fs::create_dir_all(dir.join("sub/inner")).unwrap();
        fs::write(dir.join("a.jpg"), b"x").unwrap();
        fs::write(dir.join("sub/b.jpg"), b"x").unwrap();
        fs::write(dir.join("sub/inner/c.jpg"), b"x").unwrap();
        let files_shallow = expand_items(&[dir.clone()], false, false);
        let names: Vec<String> = files_shallow
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["a.jpg"]); // 非递归：只取当前层文件，不是文件夹名
        let files_deep = expand_items(&[dir.clone()], false, true);
        assert_eq!(files_deep.len(), 3); // 递归：含子目录文件
        let root_name = dir.file_name().unwrap().to_string_lossy().to_string();
        let dirs = expand_items(&[dir.clone()], true, true);
        let dir_names: Vec<String> = dirs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(dir_names, vec![root_name, "sub".to_string()]); // 仅文件夹：名字+直接子目录，忽略文件
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn merge_sorted_dedups_existing_and_added() {
        let existing = vec![PathBuf::from("/t/10.txt"), PathBuf::from("/t/a")];
        let added = vec![PathBuf::from("/t/2.txt"), PathBuf::from("/t/a")];
        let merged = merge_sorted(existing, added);
        let names: Vec<String> = merged
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["2.txt", "10.txt", "a"]);
    }

    #[test]
    fn dirs_only_progress_counts_folders_separately_from_files() {
        let dir = temp_dir("dirs_progress");
        fs::create_dir_all(dir.join("sub1/inner")).unwrap();
        fs::create_dir_all(dir.join("sub2")).unwrap();
        for name in ["a.jpg", "b.jpg", "c.txt"] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        let mut last = (0usize, 0usize);
        let items = expand_items_with_progress(&[dir.clone()], true, false, &mut |checked, found| {
            last = (checked, found);
        });
        // 结果：根目录本身 + 两个直接子目录；不递归、不含文件。
        let mut names: Vec<String> = items
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        names.sort();
        let root_name = dir.file_name().unwrap().to_string_lossy().to_string();
        let mut expected = vec![root_name, "sub1".to_string(), "sub2".to_string()];
        expected.sort();
        assert_eq!(names, expected);
        // 进度：已检查 = 根自身 1 + 根下直接条目 5；已收集 = 3 个文件夹（文件不计入）。
        assert_eq!(last, (6, 3));
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn dirs_only_skips_dir_symlink_or_junction() {
        let dir = temp_dir("dirs_link");
        fs::create_dir_all(dir.join("real")).unwrap();
        fs::write(dir.join("file.txt"), b"x").unwrap();
        let link = dir.join("link");
        let mut linked = std::os::windows::fs::symlink_dir(dir.join("real"), &link).is_ok();
        if !linked {
            let link_s = link.to_string_lossy().to_string();
            let real_s = dir.join("real").to_string_lossy().to_string();
            linked = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J", &link_s, &real_s])
                .status()
                .map(|status| status.success())
                .unwrap_or(false)
                && link.exists();
        }
        if !linked {
            let _ = fs::remove_dir_all(dir);
            return; // 当前环境无法创建链接，跳过断言
        }
        let items = expand_items(&[dir.clone()], true, false);
        assert!(!items.iter().any(|p| p.ends_with("link")));
        assert!(items.iter().any(|p| p.ends_with("real")));
        let subdirs = fsops::list_subdirs(&dir).unwrap();
        assert!(!subdirs.iter().any(|p| p.ends_with("link")));
        assert!(subdirs.iter().any(|p| p.ends_with("real")));
        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn collect_files_walks_folders_and_dedups_in_natural_order() {
        let dir = temp_dir("collect_files");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("10.jpg"), b"x").unwrap();
        fs::write(dir.join("2.jpg"), b"x").unwrap();
        fs::write(dir.join("sub/1.jpg"), b"x").unwrap();
        let shallow = collect_files(&[dir.clone(), dir.join("10.jpg")], false);
        let names: Vec<String> = shallow
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["2.jpg", "10.jpg"]);
        let deep = collect_files(&[dir.clone()], true);
        assert_eq!(deep.len(), 3);
        assert_eq!(deep.last().unwrap(), &dir.join("sub").join("1.jpg"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn collect_dirs_keeps_self_and_direct_children_only() {
        let dir = temp_dir("collect_dirs");
        fs::create_dir_all(dir.join("a/deep")).unwrap();
        fs::create_dir_all(dir.join("b")).unwrap();
        fs::write(dir.join("x.txt"), b"x").unwrap();
        let items = collect_dirs(&[dir.clone()]);
        let names: Vec<String> = items
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names.len(), 3);
        assert!(names.contains(&"a".to_string()));
        assert!(names.contains(&"b".to_string()));
        assert!(!names.contains(&"deep".to_string()));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn plan_seq_items_keeps_numbering_when_name_unchanged() {
        let dir = temp_dir("seq_items");
        fs::create_dir_all(dir.join("001")).unwrap();
        let items = vec![dir.join("001"), dir.join("b.txt")];
        let plan = plan_seq_items(&items, SeqMode::All, 3, 1);
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(
            plan.changes[0].new.file_name().unwrap().to_string_lossy().to_string(),
            "002.txt"
        );
        assert_eq!(plan.skipped.len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn plan_trim_items_adds_prefix_and_keeps_ext() {        let items = vec![PathBuf::from("/t/001.txt")];
        let options = TrimOptions {
            start: 1,
            count: 0,
            from_end: false,
            include_ext: false,
            add_at_end: false,
            text: "P_".into(),
            replacement: String::new(),
        };
        let plan = plan_trim_items(&items, TrimMode::Add, &options);
        assert_eq!(
            plan.changes[0].new.file_name().unwrap().to_string_lossy().to_string(),
            "P_001.txt"
        );
    }

    #[test]
    fn list_plan_applies_two_phase_without_leftovers() {
        let dir = temp_dir("apply");
        for name in ["b.jpg", "a.jpg", "c.jpg"] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        let items = collect_files(&[dir.clone()], false);
        let plan = plan_seq_items(&items, SeqMode::All, 2, 1);
        let mut log = |_message: String| {};
        let result = fsops::apply_two_phase(&plan.changes, &mut log);
        assert_eq!(result.success, 3);
        assert_eq!(result.failed, 0);
        let mut names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["01.jpg", "02.jpg", "03.jpg"]);
        let _ = fs::remove_dir_all(dir);
    }
}
