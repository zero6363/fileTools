//! ㉒ Robocopy 极速复制：直接调用系统 `robocopy.exe`，不经过 shell。
//!
//! 参数与 Python `build_robocopy_args` 一致；返回码 0–7 都算正常，8 及以上判失败。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Options {
    pub threads: u32,
    pub restart: bool,
    pub retry: u32,
    pub wait: u32,
    pub show_files: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            threads: 16,
            restart: true,
            retry: 1,
            wait: 2,
            show_files: false,
        }
    }
}

pub fn find_exe() -> Option<PathBuf> {
    if let Some(root) = std::env::var_os("SystemRoot") {
        let candidate = PathBuf::from(root).join("System32").join("robocopy.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let candidate = dir.join("robocopy.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn build_args(src: &Path, dst: &Path, options: &Options) -> Vec<String> {
    let mut args = vec![
        src.to_string_lossy().to_string(),
        dst.to_string_lossy().to_string(),
        "/E".to_string(),
        format!("/MT:{}", options.threads.clamp(1, 128)),
        format!("/R:{}", options.retry.min(10)),
        format!("/W:{}", options.wait.min(60)),
        "/NP".to_string(),
        "/NJH".to_string(),
        "/XJ".to_string(),
        "/DCOPY:DAT".to_string(),
    ];
    if options.restart {
        args.push("/Z".to_string());
    }
    if !options.show_files {
        args.push("/NFL".to_string());
        args.push("/NDL".to_string());
    }
    args
}

/// 目标目录是否落在源目录里面（会造成递归复制）。
pub fn target_inside_source(src: &Path, dst: &Path) -> bool {
    let normalize = |path: &Path| -> PathBuf {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|dir| dir.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        };
        let mut clean = PathBuf::new();
        for component in absolute.components() {
            match component {
                std::path::Component::ParentDir => {
                    clean.pop();
                }
                std::path::Component::CurDir => {}
                other => clean.push(other.as_os_str()),
            }
        }
        clean
    };
    normalize(dst).starts_with(normalize(src))
}

pub fn run(
    src: &Path,
    dst: &Path,
    options: &Options,
    log: &mut impl FnMut(String, i32),
) -> Result<i32, String> {
    let exe = find_exe().ok_or_else(|| {
        "未找到 Windows 自带的 robocopy.exe，无法执行复制。".to_string()
    })?;
    if target_inside_source(src, dst) {
        return Err("目标文件夹不能放在源文件夹里面（会造成递归复制）。".into());
    }
    let args = build_args(src, dst, options);
    log(
        format!(
            "线程数 {}（建议 8–16；机械硬盘/网络共享可从 4–8 起，SSD 可试 16–32；/MT 上限 128，超过后受磁盘或网络带宽限制，未必更快）",
            options.threads.clamp(1, 128)
        ),
        0,
    );
    log(
        format!(
            "Robocopy：{} {}",
            exe.display(),
            args.iter().map(|arg| format!("\"{arg}\"")).collect::<Vec<_>>().join(" ")
        ),
        0,
    );

    let mut command = Command::new(&exe);
    command
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("无法启动 robocopy：{error}"))?;

    if let Some(stdout) = child.stdout.take() {
        read_lines(stdout, log);
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("等待 robocopy 失败：{error}"))?;
    if !output.stderr.is_empty() {
        read_lines(&output.stderr[..], log);
    }

    let code = output.status.code().unwrap_or(-1);
    if code >= 8 {
        log(
            format!(
                "Robocopy 返回码 {code}：存在复制失败或严重错误（0–7 为正常）。"
            ),
            2,
        );
    } else {
        log(format!("Robocopy 返回码 {code}（0–7 均属正常）。"), 0);
    }
    Ok(code)
}

fn read_lines<R: std::io::Read>(reader: R, log: &mut impl FnMut(String, i32)) {
    use std::io::{BufRead, BufReader};
    let mut reader = BufReader::new(reader);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) => break,
            Ok(_) => {
                let line = decode_oem(&buffer);
                let line = line.trim_end_matches(['\r', '\n']);
                if !line.trim().is_empty() {
                    log(line.to_string(), 0);
                }
            }
            Err(error) => {
                log(format!("读取 robocopy 输出失败：{error}"), 2);
                break;
            }
        }
    }
}

/// Robocopy 控制台输出走系统 OEM 代码页（中文系统是 cp936）。
/// 先按 UTF-8 解，非法字节再按 GBK 解；纯 ASCII 两种情况结果一致。
fn decode_oem(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => {
            let (text, _, _) = encoding_rs::GBK.decode(bytes);
            text.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_match_python_defaults() {
        let args = build_args(
            Path::new(r"D:\src"),
            Path::new(r"E:\dst"),
            &Options::default(),
        );
        let expected: Vec<String> = [
            "/E", "/MT:16", "/R:1", "/W:2", "/NP", "/NJH", "/XJ", "/DCOPY:DAT", "/Z", "/NFL",
            "/NDL",
        ]
        .iter()
        .map(|item| item.to_string())
        .collect();
        assert_eq!(&args[2..], expected.as_slice());
    }

    #[test]
    fn detects_target_inside_source() {
        assert!(target_inside_source(Path::new(r"D:\a"), Path::new(r"D:\a\b")));
        assert!(!target_inside_source(Path::new(r"D:\a"), Path::new(r"D:\b")));
    }
}
