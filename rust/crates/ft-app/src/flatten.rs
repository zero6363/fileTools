use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::fsops;

#[derive(Default, Debug, Clone, Copy)]
pub struct Summary {
    pub moved: usize,
    pub renamed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub removed_dirs: u32,
}

fn candidate_key(path: &Path) -> String {
    path.file_name()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn split_name(name: &str) -> (String, String) {
    match name.rfind('.') {
        Some(0) | None => (name.to_string(), String::new()),
        Some(pos) => (name[..pos].to_string(), name[pos..].to_string()),
    }
}

fn collect_recursive(dir: &Path, root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_dir = fs::symlink_metadata(&path)
            .map(|meta| meta.file_type().is_dir())
            .unwrap_or(false);
        if is_dir {
            collect_recursive(&path, root, out);
        } else if dir != root
            && fs::symlink_metadata(&path)
                .map(|meta| meta.file_type().is_file())
                .unwrap_or(false)
        {
            out.push(path);
        }
    }
}

fn collect_one_level(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let sub = entry.path();
        let is_dir = fs::symlink_metadata(&sub)
            .map(|meta| meta.file_type().is_dir())
            .unwrap_or(false);
        if !is_dir {
            continue;
        }
        let Ok(files) = fs::read_dir(&sub) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if fs::symlink_metadata(&path)
                .map(|meta| meta.file_type().is_file())
                .unwrap_or(false)
            {
                out.push(path);
            }
        }
    }
}

fn move_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fsops::rename_light(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::copy(src, dst)?;
            fs::remove_file(src)
        }
    }
}

/// 完成弹窗文案：把统计数字直接展示给用户。
pub fn completion_text(summary: &Summary) -> String {
    format!(
        "完成 {} 个，重命名 {} 个，跳过 {} 个，失败 {} 个，删除空文件夹 {} 个。\n详情见运行日志。",
        summary.moved, summary.renamed, summary.skipped, summary.failed, summary.removed_dirs
    )
}

pub fn run(
    root: &Path,
    recursive: bool,
    delete_empty: bool,
    rename_on_conflict: bool,
    log: &mut impl FnMut(String),
) -> Result<Summary, String> {
    if !root.is_dir() {
        return Err(format!("根目录不存在或无法访问：{}", root.display()));
    }
    let root = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| format!("获取当前目录失败：{error}"))?
            .join(root)
    };

    let mut to_move = Vec::new();
    if recursive {
        collect_recursive(&root, &root, &mut to_move);
    } else {
        collect_one_level(&root, &mut to_move);
    }
    log(format!(
        "共找到 {} 个待移动文件（{}）...",
        to_move.len(),
        if recursive {
            "递归所有层级子目录"
        } else {
            "仅一级子目录"
        }
    ));

    // 性能关键：原来每个候选名都要在磁盘上 exists() 一次（Windows 会打开文件句柄），
    // 1 万个重名文件可扩展到约 50 万次探测。改为进函数时读一次根目录，
    // 之后所有占用判断都在内存 HashSet 里完成；每次成功移动再登记新名字。
    let mut used: HashSet<String> = match fs::read_dir(&root) {
        Ok(entries) => entries
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_lowercase())
            .collect(),
        Err(_) => HashSet::new(),
    };

    let mut summary = Summary::default();
    for src in to_move {
        let Some(name) = src.file_name().map(|value| value.to_string_lossy().to_string()) else {
            summary.failed += 1;
            log(format!("  移动失败：{}（文件名无效）", src.display()));
            continue;
        };
        let key = name.to_lowercase();
        let final_path = root.join(&name);
        if used.contains(&key) {
            if !rename_on_conflict {
                summary.skipped += 1;
                log(format!("  已存在同名文件，跳过（防止覆盖）：{name}"));
                continue;
            }
            let (stem, ext) = split_name(&name);
            let mut index = 1usize;
            let candidate = loop {
                let candidate = root.join(format!("{stem}_{index}{ext}"));
                if !used.contains(&candidate_key(&candidate)) {
                    break candidate;
                }
                index += 1;
            };
            summary.renamed += 1;
            log(format!(
                "  重名自动改名：{name} -> {}",
                candidate.file_name().unwrap_or_default().to_string_lossy()
            ));
            match move_file(&src, &candidate) {
                Ok(()) => {
                    summary.moved += 1;
                    used.insert(candidate_key(&candidate));
                }
                Err(error) => {
                    summary.failed += 1;
                    log(format!("  移动失败：{} -> {error}", src.display()));
                }
            }
        } else {
            match move_file(&src, &final_path) {
                Ok(()) => {
                    summary.moved += 1;
                    used.insert(key);
                }
                Err(error) => {
                    summary.failed += 1;
                    log(format!("  移动失败：{} -> {error}", src.display()));
                }
            }
        }
        if summary.moved > 0 && summary.moved % 500 == 0 {
            log(format!("  已移动 {} 个 ...", summary.moved));
        }
    }

    log(format!(
        "移动完成：成功 {} 个，重名改名 {} 个，跳过同名 {} 个，失败 {} 个。",
        summary.moved, summary.renamed, summary.skipped, summary.failed
    ));

    if delete_empty {
        let (_, removed) = super::empty_dirs::remove_empty_loop(&root, log)?;
        summary.removed_dirs = removed;
    }
    Ok(summary)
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
        let dir = std::env::temp_dir().join(format!("ft-flatten-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn completion_text_shows_all_counts() {
        let summary = Summary { moved: 12, renamed: 3, skipped: 2, failed: 1, removed_dirs: 4 };
        let text = completion_text(&summary);
        assert!(text.contains("完成 12 个"));
        assert!(text.contains("重命名 3 个"));
        assert!(text.contains("跳过 2 个"));
        assert!(text.contains("失败 1 个"));
        assert!(text.contains("删除空文件夹 4 个"));
    }

    #[test]
    fn renames_multiple_sources_with_in_memory_name_set() {
        let root = temp_dir("multi");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        fs::write(root.join("a").join("same.txt"), b"a").unwrap();
        fs::write(root.join("b").join("same.txt"), b"b").unwrap();

        let summary = run(&root, true, false, true, &mut |_| {}).unwrap();
        assert_eq!(summary.moved, 2);
        assert_eq!(summary.renamed, 1);
        assert!(root.join("same.txt").exists());
        assert!(root.join("same_1.txt").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn moves_files_and_skips_conflicts() {
        let root = temp_dir("skip");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("same.txt"), b"root").unwrap();
        fs::write(root.join("sub").join("same.txt"), b"sub").unwrap();
        fs::write(root.join("sub").join("other.txt"), b"other").unwrap();

        let summary = run(&root, true, false, false, &mut |_| {}).unwrap();
        assert_eq!(summary.moved, 1);
        assert_eq!(summary.skipped, 1);
        assert_eq!(fs::read(root.join("same.txt")).unwrap(), b"root");
        assert!(!root.join("sub").join("other.txt").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn renames_conflicts_without_overwriting() {
        let root = temp_dir("rename");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("same.txt"), b"root").unwrap();
        fs::write(root.join("sub").join("same.txt"), b"sub").unwrap();

        let summary = run(&root, true, false, true, &mut |_| {}).unwrap();
        assert_eq!(summary.moved, 1);
        assert_eq!(summary.renamed, 1);
        assert_eq!(fs::read(root.join("same.txt")).unwrap(), b"root");
        assert!(root.join("same_1.txt").exists());
        let _ = fs::remove_dir_all(root);
    }
}
