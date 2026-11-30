//! ⑲ 加密包分类：zip / 7z / rar 的加密判定与移动。
//!
//! 判定口径对应 Python `tab_media.check_archive_encrypted`：
//! - zip 读中央目录的通用标志位 bit0；
//! - 7z 读 next header，出现 AES-256 编解码器 ID 即加密；明文头里没有 AES 才能判「未加密」；
//! - rar 读文件头标志（RAR4）/ 加密头（RAR5）。RAR5 的文件级加密依赖完整的头解析，
//!   这里只做保守判断：确认不了就返回 Unknown，交给用户手动确认，绝不误报「未加密」。

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::fsops;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encrypted {
    Yes,
    No,
    Unknown,
}

const ZIP_SIG_LOCAL: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
const ZIP_SIG_CENTRAL: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
const ZIP_SIG_EOCD: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const SEVEN_ZIP_SIG: [u8; 6] = [0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c];
const SEVEN_ZIP_AES: [u8; 4] = [0x06, 0xf1, 0x07, 0x01];
const SEVEN_ZIP_MAX_HEADER: u64 = 8 << 20;

fn read_at(file: &mut File, offset: u64, length: usize) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = vec![0u8; length];
    file.read_exact(&mut buffer)?;
    Ok(buffer)
}

fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    data.get(offset..offset + 2)
        .map(|slice| u16::from_le_bytes([slice[0], slice[1]]))
}

fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    data.get(offset..offset + 4)
        .map(|slice| u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn u64_at(data: &[u8], offset: usize) -> Option<u64> {
    data.get(offset..offset + 8).map(|slice| {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(slice);
        u64::from_le_bytes(bytes)
    })
}

/// zip：中央目录里任意一条记录的通用标志位 bit0 为 1 即加密。
pub fn zip_encrypted(path: &Path) -> Encrypted {
    let Ok(mut file) = File::open(path) else {
        return Encrypted::Unknown;
    };
    let Ok(meta) = file.metadata() else {
        return Encrypted::Unknown;
    };
    let size = meta.len();
    let tail_len = size.min(66_000) as usize;
    let Ok(tail) = read_at(&mut file, size - tail_len as u64, tail_len) else {
        return Encrypted::Unknown;
    };
    let Some(position) = tail.windows(4).rposition(|window| window == ZIP_SIG_EOCD) else {
        return Encrypted::Unknown;
    };
    let Some(count) = u16_at(&tail, position + 10) else {
        return Encrypted::Unknown;
    };
    if count == 0 {
        return Encrypted::No;
    }
    let Some(offset) = u32_at(&tail, position + 16) else {
        return Encrypted::Unknown;
    };
    if offset == u32::MAX || count == u16::MAX {
        // zip64：目录偏移不是 32 位，交给上层当「判断不了」。
        return Encrypted::Unknown;
    }
    let mut cursor = offset as u64;
    for _ in 0..count {
        let Ok(header) = read_at(&mut file, cursor, 46) else {
            return Encrypted::Unknown;
        };
        if header[..4] != ZIP_SIG_CENTRAL {
            return Encrypted::Unknown;
        }
        let Some(flags) = u16_at(&header, 8) else {
            return Encrypted::Unknown;
        };
        if flags & 0x0001 != 0 {
            return Encrypted::Yes;
        }
        let name_len = u16_at(&header, 28).unwrap_or(0) as u64;
        let extra_len = u16_at(&header, 30).unwrap_or(0) as u64;
        let comment_len = u16_at(&header, 32).unwrap_or(0) as u64;
        cursor += 46 + name_len + extra_len + comment_len;
    }
    Encrypted::No
}

/// 7z：与 Python `_7z_header_flag` 完全一致。
pub fn seven_zip_encrypted(path: &Path) -> Encrypted {
    let Ok(mut file) = File::open(path) else {
        return Encrypted::Unknown;
    };
    let Ok(size) = file.metadata().map(|meta| meta.len()) else {
        return Encrypted::Unknown;
    };
    let Ok(signature) = read_at(&mut file, 0, 32) else {
        return Encrypted::Unknown;
    };
    if signature[..6] != SEVEN_ZIP_SIG {
        return Encrypted::Unknown;
    }
    let Some(offset) = u64_at(&signature, 12) else {
        return Encrypted::Unknown;
    };
    let Some(length) = u64_at(&signature, 20) else {
        return Encrypted::Unknown;
    };
    if offset == 0 || length == 0 || length > SEVEN_ZIP_MAX_HEADER {
        return Encrypted::Unknown;
    }
    if 32 + offset + length > size {
        return Encrypted::Unknown;
    }
    let Ok(head) = read_at(&mut file, 32 + offset, length as usize) else {
        return Encrypted::Unknown;
    };
    if head.is_empty() {
        return Encrypted::Unknown;
    }
    if head.windows(4).any(|window| window == SEVEN_ZIP_AES) {
        return Encrypted::Yes;
    }
    if head[0] == 0x01 {
        Encrypted::No
    } else {
        Encrypted::Unknown
    }
}

fn rar5_vint(data: &[u8], cursor: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *data.get(*cursor)?;
        *cursor += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

/// RAR4：主头 MHD_PASSWORD 或任一条文件头 LHD_PASSWORD 即加密。
fn rar4_encrypted(mut file: File) -> Encrypted {
    const RAR4_MAIN: u8 = 0x73;
    const RAR4_FILE: u8 = 0x74;
    const RAR4_END: u8 = 0x7b;
    const MHD_PASSWORD: u16 = 0x0080;
    const LHD_PASSWORD: u16 = 0x0004;

    let Ok(total) = file.metadata().map(|meta| meta.len()) else {
        return Encrypted::Unknown;
    };
    let mut cursor = 7u64;
    for _ in 0..4096 {
        if cursor + 7 > total {
            return Encrypted::Unknown;
        }
        let Ok(header) = read_at(&mut file, cursor, 7) else {
            return Encrypted::Unknown;
        };
        let block_type = header[2];
        let flags = u16::from_le_bytes([header[3], header[4]]);
        let head_size = u16::from_le_bytes([header[5], header[6]]) as u64;
        if head_size < 7 {
            return Encrypted::Unknown;
        }
        if block_type == RAR4_MAIN && flags & MHD_PASSWORD != 0 {
            return Encrypted::Yes;
        }
        if block_type == RAR4_FILE && flags & LHD_PASSWORD != 0 {
            return Encrypted::Yes;
        }
        if block_type == RAR4_END {
            return Encrypted::No;
        }
        let mut advance = head_size;
        if flags & 0x8000 != 0 {
            let Ok(add) = read_at(&mut file, cursor + 7, 4) else {
                return Encrypted::Unknown;
            };
            advance += u32::from_le_bytes([add[0], add[1], add[2], add[3]]) as u64;
        }
        if advance == 0 || cursor + advance > total {
            return Encrypted::Unknown;
        }
        cursor += advance;
    }
    Encrypted::Unknown
}

/// RAR5：走块头，type 4（加密头）说明连文件名都加密。
/// 文件级加密需要解析文件头的 extra area，这里不做猜测——判不了就 Unknown。
fn rar5_encrypted(mut file: File) -> Encrypted {
    let Ok(total) = file.metadata().map(|meta| meta.len()) else {
        return Encrypted::Unknown;
    };
    let mut cursor = 8u64;
    for _ in 0..4096 {
        if cursor + 5 > total {
            return Encrypted::Unknown;
        }
        let Ok(fixed) = read_at(&mut file, cursor, 4) else {
            return Encrypted::Unknown;
        };
        let _crc = u32::from_le_bytes([fixed[0], fixed[1], fixed[2], fixed[3]]);
        let mut header_size_cursor = 0usize;
        let Ok(length_bytes) = read_at(&mut file, cursor + 4, 10) else {
            return Encrypted::Unknown;
        };
        let Some(header_size) = rar5_vint(&length_bytes, &mut header_size_cursor) else {
            return Encrypted::Unknown;
        };
        if header_size == 0 || header_size > (1 << 20) {
            return Encrypted::Unknown;
        }
        let header_at = cursor + 4 + header_size_cursor as u64;
        if header_at + header_size > total {
            return Encrypted::Unknown;
        }
        let Ok(header) = read_at(&mut file, header_at, header_size as usize) else {
            return Encrypted::Unknown;
        };
        let mut index = 0usize;
        let Some(header_type) = rar5_vint(&header, &mut index) else {
            return Encrypted::Unknown;
        };
        if header_type == 4 {
            return Encrypted::Yes;
        }
        if header_type == 5 {
            return Encrypted::Unknown;
        }
        cursor = header_at + header_size;
    }
    Encrypted::Unknown
}

pub fn rar_encrypted(path: &Path) -> Encrypted {
    let Ok(mut file) = File::open(path) else {
        return Encrypted::Unknown;
    };
    let Ok(signature) = read_at(&mut file, 0, 8) else {
        return Encrypted::Unknown;
    };
    if signature.starts_with(b"Rar!\x1a\x07\x00") {
        return rar4_encrypted(file);
    }
    if signature.starts_with(b"Rar!\x1a\x07\x01\x00") {
        return rar5_encrypted(file);
    }
    Encrypted::Unknown
}

pub fn check(path: &Path) -> Encrypted {
    match path
        .extension()
        .map(|value| value.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
        .as_str()
    {
        "zip" => {
            // 空文件 / 非 zip 头直接当判断不了，避免把普通文件误当未加密。
            let mut header = [0u8; 4];
            match File::open(path).and_then(|mut file| file.read_exact(&mut header)) {
                Ok(()) if header == ZIP_SIG_LOCAL || header == ZIP_SIG_EOCD => zip_encrypted(path),
                _ => Encrypted::Unknown,
            }
        }
        "7z" => seven_zip_encrypted(path),
        "rar" => rar_encrypted(path),
        _ => Encrypted::Unknown,
    }
}

#[derive(Debug, Default)]
pub struct Summary {
    pub moved: usize,
    pub plain: usize,
    pub unknown: usize,
    pub failed: usize,
}

/// 扫描目录，把加密包移动到 `root/<目标文件夹名>/`；未加密跳过，判不了的单独列出。
pub fn sort_archives(
    root: &Path,
    suffixes: &[String],
    folder_name: &str,
    recursive: bool,
    log: &mut impl FnMut(String),
) -> Result<Summary, String> {
    if !root.is_dir() {
        return Err(format!("目录不存在：{}", root.display()));
    }
    let folder_name = folder_name.trim();
    let folder_name = if folder_name.is_empty() { "加密" } else { folder_name };
    let target = root.join(folder_name);
    let mut summary = Summary::default();

    let files = fsops::list_files(root, recursive)?;
    for path in files {
        // 跳过目标文件夹自身，避免二次运行时把已归档的包再扫一遍。
        if path.starts_with(&target) {
            continue;
        }
        let ext = path
            .extension()
            .map(|value| value.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if !suffixes.iter().any(|suffix| suffix == &ext) {
            continue;
        }
        match check(&path) {
            Encrypted::Yes => {
                fs::create_dir_all(&target)
                    .map_err(|error| format!("无法创建目录 {}：{error}", target.display()))?;
                let dest = fsops::unique_path(&target.join(path.file_name().unwrap_or_default()));
                match fs::rename(&path, &dest).or_else(|_| {
                    fs::copy(&path, &dest).and_then(|_| fs::remove_file(&path))
                }) {
                    Ok(()) => {
                        summary.moved += 1;
                        log(format!(
                            "【加密】已移动: {} -> {}/{}",
                            path.file_name().unwrap_or_default().to_string_lossy(),
                            folder_name,
                            dest.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Err(error) => {
                        summary.failed += 1;
                        log(format!(
                            "【加密】移动失败: {}：{error}",
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                }
            }
            Encrypted::No => {
                summary.plain += 1;
                log(format!(
                    "【未加密】跳过: {}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
            Encrypted::Unknown => {
                summary.unknown += 1;
                log(format!(
                    "【无法判断】{}（可能是特殊压缩方法或损坏，请手动确认）",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
        }
    }
    log(format!(
        "处理完成：加密 {} 个（已移入 [{}]），未加密 {} 个，无法判断 {} 个，失败 {} 个。",
        summary.moved, folder_name, summary.plain, summary.unknown, summary.failed
    ));
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use super::*;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ft-archives-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_zip(path: &Path, encrypted: bool) {
        // 最小可解析的 zip：本地头 + 中央目录 + EOCD，只关心标志位。
        let flags: u16 = if encrypted { 1 } else { 0 };
        let name = b"a";
        let mut data = Vec::new();
        // 本地文件头（30 字节 + 文件名）
        data.extend_from_slice(&ZIP_SIG_LOCAL);
        data.extend_from_slice(&20u16.to_le_bytes());
        data.extend_from_slice(&flags.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&(name.len() as u16).to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(name);

        let central_offset = data.len() as u32;
        // 中央目录头（46 字节 + 文件名）
        data.extend_from_slice(&ZIP_SIG_CENTRAL);
        data.extend_from_slice(&20u16.to_le_bytes());
        data.extend_from_slice(&20u16.to_le_bytes());
        data.extend_from_slice(&flags.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&(name.len() as u16).to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(name);
        let central_size = data.len() as u32 - central_offset;

        // EOCD
        data.extend_from_slice(&ZIP_SIG_EOCD);
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&central_size.to_le_bytes());
        data.extend_from_slice(&central_offset.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());

        let mut file = File::create(path).unwrap();
        file.write_all(&data).unwrap();
    }

    #[test]
    fn zip_flag_is_detected() {
        let dir = temp_dir("zip");
        let plain = dir.join("plain.zip");
        let locked = dir.join("locked.zip");
        write_zip(&plain, false);
        write_zip(&locked, true);
        assert_eq!(check(&plain), Encrypted::No);
        assert_eq!(check(&locked), Encrypted::Yes);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sort_moves_only_encrypted() {
        let dir = temp_dir("sort");
        write_zip(&dir.join("a.zip"), true);
        write_zip(&dir.join("b.zip"), false);
        fs::write(dir.join("c.txt"), b"x").unwrap();
        let result = sort_archives(
            &dir,
            &["zip".to_string()],
            "加密",
            false,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(result.moved, 1);
        assert!(dir.join("加密").join("a.zip").exists());
        assert!(dir.join("b.zip").exists());
        let _ = fs::remove_dir_all(dir);
    }
}
