//! 全站共用的文件操作原语：自然排序、唯一命名、两阶段批量改名。
//!
//! 这些规则直接对应 Python 版 `toolbox/common.py` 的
//! `natural_key` / `get_unique_path` 与 `tab_rename.py` 的 `execute_seq_plan`，
//! 改动前先对照 `docs/requirements-digest.md` §4.1。

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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

/// 一次性算好的自然排序键：文本段 (0,0,text)，数字段 (1,位数,去前导零的数字)。
/// 海量文件排序时用 `sort_by_cached_key` 调它，避免每次比较都重新 lower/chunks。
pub type NaturalKey = Vec<(u8, usize, String)>;

pub fn natural_key(text: &str) -> NaturalKey {
    let lower = text.to_lowercase();
    chunks(&lower)
        .into_iter()
        .map(|chunk| match chunk {
            Chunk::Text(value) => (0, 0, value.to_string()),
            Chunk::Num(value) => {
                let digits = value.trim_start_matches('0');
                let digits = if digits.is_empty() { "0" } else { digits };
                (1, digits.len(), digits.to_string())
            }
        })
        .collect()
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

/// 本次批量改名的临时名标识：进程号 + 启动纳秒 + 批次序号。
/// 不再复用「索引 + 原文件名」，避免上一次中断留下的 `.__tb_tmp_*`
/// 让 `while path_exists` 在同名路径上反复试探。
static TEMP_RUN_SEQ: AtomicU64 = AtomicU64::new(0);

fn new_temp_run_id() -> String {
    let seq = TEMP_RUN_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{:x}_{nanos:x}_{seq:x}", std::process::id())
}

/// 两阶段批量改名：先全部改到唯一临时名，再改成正式名。
///
/// 第二阶段发现目标名被计划外文件占用时，把该项还原回原名并跳过，
/// 绝不覆盖（与 Python `execute_seq_plan` 一致）。
pub fn apply_two_phase(changes: &[Change], log: &mut impl FnMut(String)) -> ApplyResult {
    let mut result = ApplyResult::default();
    let mut staged: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();
    let total = changes.len();
    // 整批共用一个唯一标识，正常情况下临时名一次就能命中空闲路径；
    // 少量历史残留也只会多试一次，不再逐个下划线试探。
    let run_id = new_temp_run_id();
    let phase_started = Instant::now();

    'changes: for (index, change) in changes.iter().enumerate() {
        if total <= 50 {
            log(format!(
                "第一阶段 {}/{}：{}",
                index + 1,
                total,
                change.old.display()
            ));
        }
        let old_check_started = Instant::now();
        let old_exists = path_exists(&change.old);
        if old_check_started.elapsed().as_millis() >= 500 {
            log(format!(
                "诊断：检查原路径耗时 {:.2} 秒：{}",
                old_check_started.elapsed().as_secs_f64(),
                change.old.display()
            ));
        }
        if !old_exists {
            result.skipped += 1;
            log(format!("跳过（原文件不存在）：{}", change.old.display()));
            continue;
        }
        let name = change
            .old
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| "item".to_string());
        // 保留原名的前 32 个字符，崩溃后仍能看出临时项对应谁；批次 ID 保证不撞历史残留。
        let mut hint: String = name.chars().take(32).collect();
        while hint.ends_with('.') || hint.ends_with(' ') {
            hint.pop();
        }
        let temp_base = if hint.is_empty() {
            format!(".__tb_tmp_{run_id}_{index}")
        } else {
            format!(".__tb_tmp_{run_id}_{index}_{hint}")
        };
        let mut temp_name = temp_base.clone();
        let mut collisions = 0u32;
        let temp_check_started = Instant::now();
        while path_exists(&change.old.with_file_name(&temp_name)) {
            collisions += 1;
            if collisions > 1000 {
                result.failed += 1;
                let message = format!(
                    "失败（第一阶段）：{} 临时名连续冲突超过 1000 次，未改名",
                    change.old.display()
                );
                log(message.clone());
                result.errors.push(message);
                continue 'changes;
            }
            temp_name = format!("{temp_base}_{collisions}");
        }
        let temp = change.old.with_file_name(&temp_name);
        if temp_check_started.elapsed().as_millis() >= 500 {
            log(format!(
                "诊断：检查临时名耗时 {:.2} 秒（冲突 {} 次）：{}",
                temp_check_started.elapsed().as_secs_f64(),
                collisions,
                change.old.display()
            ));
        }
        if collisions > 0 {
            log(format!(
                "提示：第 {} 项临时名冲突 {} 次，已避开为 {}",
                index + 1,
                collisions,
                temp.display()
            ));
        }
        let rename_started = Instant::now();
        match rename_light(&change.old, &temp) {
            Ok(()) => {
                let elapsed = rename_started.elapsed();
                if elapsed.as_millis() >= 500 {
                    log(format!(
                        "诊断：第一阶段改名耗时 {:.2} 秒：{}",
                        elapsed.as_secs_f64(),
                        change.old.display()
                    ));
                }
                staged.push((temp, change.new.clone(), change.old.clone()));
            }
            Err(error) => {
                result.failed += 1;
                let message = format!("失败（第一阶段）：{} -> {error}", change.old.display());
                log(message.clone());
                result.errors.push(message);
            }
        }
    }
    if phase_started.elapsed().as_millis() >= 2_000 {
        log(format!(
            "诊断：第一阶段完成，用时 {:.2} 秒；已暂存 {} 项",
            phase_started.elapsed().as_secs_f64(),
            staged.len()
        ));
    }

    for (temp, target, original) in staged {
        let target_check_started = Instant::now();
        let target_exists = path_exists(&target);
        if target_check_started.elapsed().as_millis() >= 500 {
            log(format!(
                "诊断：检查目标名耗时 {:.2} 秒：{}",
                target_check_started.elapsed().as_secs_f64(),
                target.display()
            ));
        }
        if target_exists {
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
        let rename_started = Instant::now();
        match rename_light(&temp, &target) {
            Ok(()) => {
                result.success += 1;
                let elapsed = rename_started.elapsed();
                if elapsed.as_millis() >= 500 {
                    log(format!(
                        "诊断：第二阶段改名耗时 {:.2} 秒：{}",
                        elapsed.as_secs_f64(),
                        original.display()
                    ));
                }
                log(format!(
                    "成功：{} -> {}",
                    original.display(),
                    target.display()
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

pub fn is_network_path(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.starts_with("\\\\") || text.starts_with("//")
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetVolumeNameForVolumeMountPointW(
        mount_point: *const u16,
        volume_name: *mut u16,
        buffer_length: u32,
    ) -> i32;
}

#[cfg(windows)]
#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(
        hkey: isize,
        sub_key: *const u16,
        value_name: *const u16,
        flags: u32,
        value_type: *mut u32,
        data: *mut std::ffi::c_void,
        data_size: *mut u32,
    ) -> i32;
}

#[cfg(windows)]
fn wide_text(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn drive_root(path: &Path) -> Option<String> {
    let text = path.to_string_lossy();
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        Some(format!("{}:\\", &text[..1]))
    } else {
        None
    }
}

#[cfg(windows)]
fn recycle_disabled_root(root: &str) -> bool {
    let root_wide = wide_text(root);
    let mut volume = [0u16; 64];
    let ok = unsafe {
        GetVolumeNameForVolumeMountPointW(
            root_wide.as_ptr(),
            volume.as_mut_ptr(),
            volume.len() as u32,
        )
    };
    if ok == 0 {
        return false;
    }
    let end = volume.iter().position(|value| *value == 0).unwrap_or(volume.len());
    let volume = String::from_utf16_lossy(&volume[..end]);
    let guid = volume
        .strip_prefix("\\\\?\\Volume")
        .unwrap_or(&volume)
        .trim_end_matches('\\');
    if guid.is_empty() {
        return false;
    }
    let sub_key = wide_text(&format!(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\BitBucket\\Volume\\{guid}"
    ));
    let value_name = wide_text("NukeOnDelete");
    let mut data: u32 = 0;
    let mut data_size = std::mem::size_of::<u32>() as u32;
    let mut value_type: u32 = 0;
    let code = unsafe {
        RegGetValueW(
            0x8000_0001isize,
            sub_key.as_ptr(),
            value_name.as_ptr(),
            0x0000_0010,
            &mut value_type,
            &mut data as *mut u32 as *mut std::ffi::c_void,
            &mut data_size,
        )
    };
    code == 0 && data != 0
}

/// 返回已关闭回收站的磁盘根目录，供调用方在清理前阻止永久删除。
#[cfg(windows)]
pub fn recycle_disabled_roots(paths: &[PathBuf]) -> Vec<String> {
    let mut roots: Vec<String> = Vec::new();
    for path in paths {
        let Some(root) = drive_root(path) else {
            continue;
        };
        if roots
            .iter()
            .any(|value| value.eq_ignore_ascii_case(&root))
        {
            continue;
        }
        if recycle_disabled_root(&root) {
            roots.push(root);
        }
    }
    roots
}

#[cfg(not(windows))]
pub fn recycle_disabled_roots(_paths: &[PathBuf]) -> Vec<String> {
    Vec::new()
}

#[cfg(windows)]
#[repr(C)]
struct ShFileOpStructW {
    hwnd: isize,
    w_func: u32,
    p_from: *const u16,
    p_to: *const u16,
    f_flags: u16,
    f_any_operations_aborted: i32,
    h_name_mappings: isize,
    lpsz_progress_title: *const u16,
}

#[cfg(windows)]
#[link(name = "shell32")]
unsafe extern "system" {
    fn SHFileOperationW(operation: *mut ShFileOpStructW) -> i32;
}

/// 批量移入回收站（不永久删除）。网络路径不允许回收站，直接返回错误。
#[cfg(windows)]
pub fn recycle_paths(paths: &[PathBuf]) -> Result<usize, String> {
    if paths.is_empty() {
        return Ok(0);
    }
    if let Some(path) = paths.iter().find(|path| is_network_path(path)) {
        return Err(format!("网络路径不支持移入回收站：{}", path.display()));
    }
    let mut from: Vec<u16> = Vec::new();
    for path in paths {
        from.extend(wide_path(path));
    }
    from.push(0); // 路径列表额外以 0 结尾，形成双 0 终止。
    let mut operation = ShFileOpStructW {
        hwnd: 0,
        w_func: 3, // FO_DELETE
        p_from: from.as_ptr(),
        p_to: std::ptr::null(),
        f_flags: 0x40 | 0x10 | 0x04 | 0x400, // ALLOWUNDO | NOCONFIRMATION | SILENT | NOERRORUI
        f_any_operations_aborted: 0,
        h_name_mappings: 0,
        lpsz_progress_title: std::ptr::null(),
    };
    let code = unsafe { SHFileOperationW(&mut operation) };
    if code != 0 {
        return Err(format!("移入回收站失败（代码 0x{code:X}）"));
    }
    if operation.f_any_operations_aborted != 0 {
        return Err("移入回收站被取消".to_string());
    }
    Ok(paths.len())
}

#[cfg(not(windows))]
pub fn recycle_paths(_paths: &[PathBuf]) -> Result<usize, String> {
    Err("当前平台不支持回收站".to_string())
}

fn file_len(path: &Path) -> Result<u64, String> {
    fs::metadata(path)
        .map(|meta| meta.len())
        .map_err(|error| format!("读取大小失败：{}：{error}", path.display()))
}

/// 把单个文件移动到目标路径，不覆盖同名文件。跨盘先复制到 `.part`，
/// 校验字节数后再改名，最后移入回收站（网络源则直接删除）。
pub fn move_duplicate_file(src: &Path, dst: &Path) -> Result<PathBuf, String> {
    if !path_exists(src) {
        return Err(format!("源文件不存在：{}", src.display()));
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("创建目标目录失败：{}：{error}", parent.display()))?;
    }
    let target = unique_path(dst);
    let src_size = file_len(src)?;

    let src_disk = src
        .components()
        .next()
        .map(|part| part.as_os_str().to_string_lossy().to_uppercase())
        .unwrap_or_default();
    let dst_disk = target
        .components()
        .next()
        .map(|part| part.as_os_str().to_string_lossy().to_uppercase())
        .unwrap_or_default();
    let same_volume = !src_disk.is_empty() && src_disk == dst_disk;

    if same_volume {
        if rename_light(src, &target).is_ok() {
            return Ok(target);
        }
    }

    let mut part_name = target.as_os_str().to_os_string();
    part_name.push(".part");
    let part = PathBuf::from(part_name);
    let _ = fs::remove_file(&part);
    let copied = fs::copy(src, &part)
        .map_err(|error| format!("复制失败：{} -> {}：{error}", src.display(), part.display()))?;
    if copied != src_size {
        let _ = fs::remove_file(&part);
        return Err(format!(
            "复制后大小不一致：{}（源 {} 字节，目标 {} 字节）",
            src.display(),
            src_size,
            copied
        ));
    }
    if let Ok(handle) = fs::OpenOptions::new().write(true).open(&part) {
        let _ = handle.sync_all();
    }
    if let Err(error) = rename_light(&part, &target) {
        let _ = fs::remove_file(&part);
        return Err(format!("复制完成但改名失败：{}：{error}", target.display()));
    }

    if is_network_path(src) {
        fs::remove_file(src)
            .map_err(|error| format!("目标已写入，但删除网络源文件失败：{}：{error}", src.display()))?;
    } else {
        recycle_paths(&[src.to_path_buf()])
            .map_err(|error| format!("目标已写入，但回收源文件失败：{}：{error}", src.display()))?;
    }
    Ok(target)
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

    #[test]
    fn two_phase_is_not_blocked_by_stale_temp_names() {
        let dir = temp_dir("stale");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        fs::write(&a, b"A").unwrap();
        // 模拟上次中断留下的旧临时项：旧命名依赖索引和原名，可能大量堆积。
        for index in 0..30 {
            fs::write(dir.join(format!(".__tb_tmp_{index}_a.txt")), b"stale").unwrap();
        }
        let started = Instant::now();
        let result = apply_two_phase(
            &[Change { old: a.clone(), new: b.clone() }],
            &mut |_| {},
        );
        assert_eq!((result.success, result.failed), (1, 0));
        assert_eq!(fs::read(&b).unwrap(), b"A");
        assert!(started.elapsed().as_secs() < 5);
        assert_eq!(fs::read(dir.join(".__tb_tmp_0_a.txt")).unwrap(), b"stale");
        let _ = fs::remove_dir_all(dir);
    }
}
