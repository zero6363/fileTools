use std::fs;
use std::path::{Path, PathBuf};
use crate::fsops;

#[derive(Clone, Debug)]
pub struct PlanItem {
    pub old: PathBuf,
    pub new: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub root: PathBuf,
    pub items: Vec<PlanItem>,
    pub long_paths: Vec<String>,
}

pub fn clean_path(raw: &str) -> PathBuf {
    let text = raw.trim().trim_matches('"').trim_matches('\'');
    PathBuf::from(text)
}

fn safe_filename(name: &str) -> String {
    name.chars()
        .map(|ch| match ch {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => ch,
        })
        .collect()
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(0) | None => (name, ""),
        Some(pos) => (&name[..pos], &name[pos..]),
    }
}

pub fn relative_display(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let mut text = String::from(".\\");
    text.push_str(
        &rel.components()
            .map(|part| part.as_os_str().to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join("\\"),
    );
    text
}

fn walk_files(root: &Path, recursive: bool, out: &mut Vec<(PathBuf, PathBuf)>) -> Result<(), String> {
    if recursive {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = fs::read_dir(&dir)
                .map_err(|error| format!("读取目录失败：{}（{error}）", dir.display()))?;
            for entry in entries {
                let entry = entry.map_err(|error| format!("读取目录项失败：{error}"))?;
                let path = entry.path();
                let metadata = fs::metadata(&path)
                    .map_err(|error| format!("读取文件信息失败：{}（{error}）", path.display()))?;
                if metadata.is_dir() {
                    // 不跟随目录符号链接，避免循环。
                    if fs::symlink_metadata(&path)
                        .map(|meta| !meta.file_type().is_symlink())
                        .unwrap_or(false)
                    {
                        stack.push(path);
                    }
                } else if metadata.is_file() {
                    out.push((dir.clone(), path));
                }
            }
        }
    } else {
        let entries = fs::read_dir(root)
            .map_err(|error| format!("读取目录失败：{}（{error}）", root.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("读取目录项失败：{error}"))?;
            out.push((root.to_path_buf(), entry.path()));
        }
    }
    Ok(())
}

pub fn plan(root: &Path, recursive: bool, use_root_name: bool) -> Result<Plan, String> {
    if !root.is_dir() {
        return Err(format!("文件夹不存在或无法访问：{}", root.display()));
    }
    let root = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| format!("获取当前目录失败：{error}"))?
            .join(root)
    };
    let root_name = root
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();

    let mut entries = Vec::new();
    walk_files(&root, recursive, &mut entries)?;

    let mut preview = Plan {
        root: root.clone(),
        ..Plan::default()
    };
    for (dir, old_full) in entries {
        let file_name = old_full
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let relative_dir = dir.strip_prefix(&root).unwrap_or(Path::new(""));
        let mut name_parts: Vec<String> = Vec::new();
        if use_root_name {
            name_parts.push(root_name.clone());
        }
        if !relative_dir.as_os_str().is_empty() {
            for part in relative_dir.components() {
                name_parts.push(part.as_os_str().to_string_lossy().to_string());
            }
        }

        let (stem, ext) = split_ext(&file_name);
        if name_parts.is_empty() {
            continue;
        }
        name_parts.push(stem.to_string());
        let new_base = safe_filename(&name_parts.join("-"));
        let new_full = old_full.with_file_name(format!("{new_base}{ext}"));

        if !new_base.is_empty() && new_full.to_string_lossy().chars().count() > 255 {
            preview.long_paths.push(relative_display(&root, &old_full));
            continue;
        }
        if old_full == new_full {
            continue;
        }
        preview.items.push(PlanItem {
            old: old_full,
            new: new_full,
        });
    }
    Ok(preview)
}

pub fn apply(plan: &Plan, mut log: impl FnMut(&str)) -> (usize, usize, Vec<String>) {
    let mut success = 0;
    let mut failed = 0;
    let mut errors = Vec::new();
    for item in &plan.items {
        if fsops::path_exists(&item.new) {
            failed += 1;
            let message = format!("失败：{} 原因:目标文件已存在", item.old.display());
            log(&message);
            errors.push(message);
            continue;
        }
        match fs::rename(&item.old, &item.new) {
            Ok(()) => {
                success += 1;
                log(&format!(
                    "成功：{} -> {}",
                    item.old.display(),
                    item.new.display()
                ));
            }
            Err(error) => {
                failed += 1;
                let message = format!("失败：{} 原因:{error}", item.old.display());
                log(&message);
                errors.push(message);
            }
        }
    }
    (success, failed, errors)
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
        let dir = std::env::temp_dir().join(format!("ft-rename-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn split_ext_matches_python_splitext() {
        assert_eq!(split_ext("a.tar.gz"), ("a.tar", ".gz"));
        assert_eq!(split_ext(".bashrc"), (".bashrc", ""));
        assert_eq!(split_ext("plain"), ("plain", ""));
        assert_eq!(split_ext("trail."), ("trail", "."));
    }

    #[test]
    fn plan_prefixes_relative_directory_names() {
        let root = temp_dir("plan");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a.txt"), b"a").unwrap();
        fs::write(root.join("sub").join("b.jpg"), b"b").unwrap();

        let plan = plan(&root, true, true).unwrap();
        assert_eq!(plan.items.len(), 2);
        let root_name = root.file_name().unwrap().to_string_lossy().to_string();
        let names: Vec<String> = plan
            .items
            .iter()
            .map(|item| item.new.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert!(names
            .iter()
            .any(|name| name.starts_with(&format!("{root_name}-a"))));
        assert!(names
            .iter()
            .any(|name| name.starts_with(&format!("{root_name}-sub-b"))));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn plan_skips_unchanged_names_without_root_name() {
        let root = temp_dir("unchanged");
        fs::write(root.join("a.txt"), b"a").unwrap();
        let plan = plan(&root, false, false).unwrap();
        assert!(plan.items.is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn apply_never_overwrites_existing_target() {
        let root = temp_dir("apply");
        fs::write(root.join("old.txt"), b"old").unwrap();
        fs::write(root.join("new.txt"), b"new").unwrap();
        let plan = Plan {
            root: root.clone(),
            items: vec![PlanItem {
                old: root.join("old.txt"),
                new: root.join("new.txt"),
            }],
            long_paths: vec![],
        };
        let (success, failed, errors) = apply(&plan, |_| {});
        assert_eq!((success, failed), (0, 1));
        assert_eq!(errors.len(), 1);
        assert_eq!(fs::read(root.join("new.txt")).unwrap(), b"new");
        let _ = fs::remove_dir_all(root);
    }
}
