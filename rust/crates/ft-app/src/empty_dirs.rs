use std::fs;
use std::path::Path;

fn visit(dir: &Path, root: &Path, log: &mut impl FnMut(String), deleted: &mut u32) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            log(format!("  读取失败 {}: {error}", dir.display()));
            return;
        }
    };
    let mut children = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_dir = fs::symlink_metadata(&path)
            .map(|meta| meta.file_type().is_dir())
            .unwrap_or(false);
        if is_dir {
            children.push(path);
        }
    }
    for child in children {
        visit(&child, root, log, deleted);
    }

    if dir == root {
        return;
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            log(format!("  读取失败 {}: {error}", dir.display()));
            return;
        }
    };
    let mut entries = entries;
    if entries.next().is_none() {
        match fs::remove_dir(dir) {
            Ok(()) => {
                *deleted += 1;
                log(format!("  已删除：{}", dir.display()));
            }
            Err(error) => log(format!("  删除失败 {}: {error}", dir.display())),
        }
    }
}

/// 完成弹窗文案：明确展示删除数量与扫描轮次。
pub fn completion_text(rounds: u32, deleted: u32) -> String {
    format!(
        "完成：删除 {deleted} 个空文件夹（共扫描 {rounds} 轮）。\n详情见运行日志。"
    )
}

pub fn remove_empty_loop(root: &Path, log: &mut impl FnMut(String)) -> Result<(u32, u32), String> {
    if !root.is_dir() {
        return Err(format!("目录不存在或无法访问：{}", root.display()));
    }
    log(format!("开始循环扫描目录：{}", root.display()));
    let mut rounds = 0;
    let mut total = 0;
    loop {
        rounds += 1;
        let mut deleted = 0;
        visit(root, root, log, &mut deleted);
        total += deleted;
        if deleted == 0 {
            break;
        }
    }
    log(format!(
        "清理完成：共扫描 {rounds} 轮，删除 {total} 个空文件夹。"
    ));
    Ok((rounds, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ft-empty-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn completion_text_shows_deleted_count() {
        let text = completion_text(3, 12);
        assert!(text.contains("删除 12 个空文件夹"));
        assert!(text.contains("共扫描 3 轮"));
    }

    #[test]
    fn removes_nested_empty_dirs_and_keeps_root() {
        let root = temp_dir("nested");
        fs::create_dir_all(root.join("a").join("b")).unwrap();
        fs::create_dir_all(root.join("keep")).unwrap();
        fs::write(root.join("keep").join("x.txt"), b"x").unwrap();

        let (_rounds, deleted) = remove_empty_loop(&root, &mut |_| {}).unwrap();
        assert_eq!(deleted, 2);
        assert!(!root.join("a").exists());
        assert!(root.join("keep").exists());
        assert!(root.exists());
        let _ = fs::remove_dir_all(root);
    }
}
