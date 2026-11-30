//! 全站共用的文件操作原语：自然排序、唯一命名、两阶段批量改名。
//!
//! 这些规则直接对应 Python 版 `toolbox/common.py` 的
//! `natural_key` / `get_unique_path` 与 `tab_rename.py` 的 `execute_seq_plan`，
//! 改动前先对照 `docs/requirements-digest.md` §4.1。

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chunk<'a> {
    Text(&'a str),
    Num(&'a str),
}

fn chunks(text: &str) -> Vec<Chunk<'_>> {
    let bytes = text.as_bytes();
    let mut result = Vec::new();
    // 与 Python 的 re.split 一致：字符串以数字开头时，前面有一个空文本段。
    if bytes.first().is_some_and(|byte| byte.is_ascii_digit()) {
        result.push(Chunk::Text(""));
    }
    let mut start = 0usize;
    let mut index = 0usize;
    let mut in_digits = false;
    while index < bytes.len() {
        let digit = bytes[index].is_ascii_digit();
        if index == start {
            in_digits = digit;
            index += 1;
            continue;
        }
        if digit != in_digits {
            let part = &text[start..index];
            result.push(if in_digits { Chunk::Num(part) } else { Chunk::Text(part) });
            start = index;
            in_digits = digit;
        }
        index += 1;
    }
    if start < bytes.len() {
        let part = &text[start..];
        result.push(if in_digits { Chunk::Num(part) } else { Chunk::Text(part) });
    }
    result
}

fn cmp_number(a: &str, b: &str) -> Ordering {
    let a = a.trim_start_matches('0');
    let b = b.trim_start_matches('0');
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// 数值化自然排序：9 排在 10 前面；大小写不敏感（与 Python `natural_key` 一致）。
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let a = a.to_lowercase();
    let b = b.to_lowercase();
    let left = chunks(&a);
    let right = chunks(&b);
    for (x, y) in left.iter().zip(right.iter()) {
        let order = match (x, y) {
            (Chunk::Text(x), Chunk::Text(y)) => x.cmp(y),
            (Chunk::Num(x), Chunk::Num(y)) => cmp_number(x, y),
            // Python 的键把文本段记为 (0,0,text)、数字段记为 (1,int,"")，文本段永远更小。
            (Chunk::Text(_), Chunk::Num(_)) => Ordering::Less,
            (Chunk::Num(_), Chunk::Text(_)) => Ordering::Greater,
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    left.len().cmp(&right.len())
}

/// 只判断路径是否占用：Windows 上比 `Path::exists()` 轻得多，
/// 后者会打开文件句柄再关闭（海量文件改名时差距明显）。
#[inline]
pub fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

#[cfg(windows)]
unsafe extern "system" {
    fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
}

#[cfg(windows)]
fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// 不覆盖目标的轻量改名。`std::fs::rename` 在 Windows 上会带
/// MOVEFILE_REPLACE_EXISTING，杀软过滤驱动下每次都更贵；调用方已确认目标不存在。
#[cfg(windows)]
pub fn rename_light(src: &Path, dst: &Path) -> std::io::Result<()> {
    let src_wide = wide_path(src);
    let dst_wide = wide_path(dst);
    let ok = unsafe { MoveFileExW(src_wide.as_ptr(), dst_wide.as_ptr(), 0) };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(windows))]
pub fn rename_light(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::rename(src, dst)
}

pub fn sort_natural<T: AsRef<Path>>(items: &mut [T]) {
    items.sort_by(|a, b| {
        natural_cmp(
            &a.as_ref().to_string_lossy(),
            &b.as_ref().to_string_lossy(),
        )
    });
}

/// 目标已存在时生成 `_1`、`_2` 后缀的唯一路径（与 `get_unique_path` 一致）。
pub fn unique_path(path: &Path) -> PathBuf {
    if !path_exists(path) {
        return path.to_path_buf();
    }
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let ext = path
        .extension()
        .map(|value| format!(".{}", value.to_string_lossy()))
        .unwrap_or_default();
    for index in 1..10_000 {
        let candidate = path.with_file_name(format!("{stem}_{index}{ext}"));
        if !path_exists(&candidate) {
            return candidate;
        }
    }
    path.to_path_buf()
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_dir())
        .unwrap_or(false)
}

/// 收集文件；`recursive` 为真时递归所有层级。默认按自然顺序排序。
pub fn list_files(root: &Path, recursive: bool) -> Result<Vec<PathBuf>, String> {
    let mut result = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries =
            fs::read_dir(&dir).map_err(|error| format!("无法读取目录 {}：{error}", dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_dir() {
                if recursive {
                    stack.push(path);
                }
            } else if meta.file_type().is_file() {
                result.push(path);
            }
        }
    }
    sort_natural(&mut result);
    Ok(result)
}

/// 收集当前层的子文件夹（不含根目录本身），按自然顺序排序。
pub fn list_subdirs(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut result = Vec::new();
    let entries =
        fs::read_dir(root).map_err(|error| format!("无法读取目录 {}：{error}", root.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if is_real_dir(&path) {
            result.push(path);
        }
    }
    sort_natural(&mut result);
    Ok(result)
}

#[derive(Debug, Clone)]
pub struct Change {
    pub old: PathBuf,
    pub new: PathBuf,
}

#[derive(Debug, Default)]
pub struct ApplyResult {
    pub success: usize,
    pub failed: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

/// 两阶段批量改名：先全部改到唯一临时名，再改成正式名。
///
/// 第二阶段发现目标名被计划外文件占用时，把该项还原回原名并跳过，
/// 绝不覆盖（与 Python `execute_seq_plan` 一致）。
pub fn apply_two_phase(changes: &[Change], log: &mut impl FnMut(String)) -> ApplyResult {
    let mut result = ApplyResult::default();
    let mut staged: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();

    for (index, change) in changes.iter().enumerate() {
        if !path_exists(&change.old) {
            result.skipped += 1;
            log(format!("跳过（原文件不存在）：{}", change.old.display()));
            continue;
        }
        let name = change
            .old
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| "item".to_string());
        let mut temp = change
            .old
            .with_file_name(format!(".__tb_tmp_{index}_{name}"));
        while path_exists(&temp) {
            let current = temp
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_default();
            temp = temp.with_file_name(format!("{current}_"));
        }
        match rename_light(&change.old, &temp) {
            Ok(()) => staged.push((temp, change.new.clone(), change.old.clone())),
            Err(error) => {
                result.failed += 1;
                let message = format!("失败（第一阶段）：{} -> {error}", change.old.display());
                log(message.clone());
                result.errors.push(message);
            }
        }
    }

    for (temp, target, original) in staged {
        if path_exists(&target) {
            // 目标名被计划外文件占用：还原并跳过，绝不覆盖。
            let _ = rename_light(&temp, &original);
            result.failed += 1;
            let message = format!(
                "失败：{} 原因:目标文件已存在，已还原原名",
                original.display()
            );
            log(message.clone());
            result.errors.push(message);
            continue;
        }
        match rename_light(&temp, &target) {
            Ok(()) => {
                result.success += 1;
                log(format!(
                    "{} -> {}",
                    original.file_name().unwrap_or_default().to_string_lossy(),
                    target.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
            Err(error) => {
                let _ = rename_light(&temp, &original);
                result.failed += 1;
                let message = format!("失败：{} -> {error}", original.display());
                log(message.clone());
                result.errors.push(message);
            }
        }
    }
    result
}

/// 判断一个路径的新全路径是否超过 Windows 的 255 字符上限（按字符数，与 Python 一致）。
pub fn exceeds_path_limit(path: &Path) -> bool {
    path.to_string_lossy().chars().count() > 255
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ft-fsops-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn natural_order_puts_9_before_10() {
        let mut names = vec!["10.txt", "9.txt", "1.txt", "02.txt", "a10", "a2"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, vec!["1.txt", "02.txt", "9.txt", "10.txt", "a2", "a10"]);
    }

    #[test]
    fn unique_path_appends_counter() {
        let dir = temp_dir("unique");
        let file = dir.join("a.jpg");
        fs::write(&file, b"x").unwrap();
        let next = unique_path(&file);
        assert_eq!(next.file_name().unwrap(), "a_1.jpg");
        fs::write(&next, b"x").unwrap();
        assert_eq!(unique_path(&file).file_name().unwrap(), "a_2.jpg");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn two_phase_swaps_names_without_data_loss() {
        let dir = temp_dir("swap");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        fs::write(&a, b"A").unwrap();
        fs::write(&b, b"B").unwrap();
        let changes = vec![
            Change { old: a.clone(), new: b.clone() },
            Change { old: b.clone(), new: a.clone() },
        ];
        let result = apply_two_phase(&changes, &mut |_| {});
        assert_eq!((result.success, result.failed), (2, 0));
        assert_eq!(fs::read(&a).unwrap(), b"B");
        assert_eq!(fs::read(&b).unwrap(), b"A");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn two_phase_restores_when_target_is_taken() {
        let dir = temp_dir("conflict");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        fs::write(&a, b"A").unwrap();
        fs::write(&b, b"B").unwrap();
        let result = apply_two_phase(
            &[Change { old: a.clone(), new: b.clone() }],
            &mut |_| {},
        );
        assert_eq!((result.success, result.failed), (0, 1));
        assert_eq!(fs::read(&a).unwrap(), b"A");
        assert_eq!(fs::read(&b).unwrap(), b"B");
        let _ = fs::remove_dir_all(dir);
    }
}
