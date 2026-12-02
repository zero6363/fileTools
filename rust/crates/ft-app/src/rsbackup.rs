//! ⑳ ReSoBackup：Reed-Solomon 分片 + 可选 AES-256-GCM（scrypt KDF）。
//!
//! 与 Go / Python 版**逐字节兼容**：
//! - GF(2⁸) 本原多项式 0x11d，编码矩阵 = Vandermonde × 顶部单位阵的逆；
//! - 分片 31 字节头：`RSBK` + 版本 + 总数 + 阈值 + 索引 + 批次号(16) + 数据长度(4)，全大端；
//! - 加密载荷 = nonce(12) || AES-256-GCM 密文+tag；
//! - 分片尾部元数据副本：JSON + sha256(JSON) + JSON 长度(4) + `RSMR`；
//! - `.rsmeta` 字段与命名（`.rs.001`、`.rsmeta`）完全沿用。

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use crate::fsops;

const SHARD_MAGIC: &[u8; 4] = b"RSBK";
const SHARD_HEADER: usize = 31;
const META_TRAILER_MAGIC: &[u8; 4] = b"RSMR";
const META_TRAILER_OVERHEAD: usize = 4 + 4 + 32;
const MIN_SHARES: usize = 3;
const MAX_SHARES: usize = 128;
const KDF_N: u8 = 15; // 2^15 = 32768
const KDF_R: u32 = 8;
const KDF_P: u32 = 1;
const KDF_KEYLEN: usize = 32;

#[derive(Debug, Clone)]
pub struct BackupOptions {
    pub input: PathBuf,
    pub output: PathBuf,
    pub shares: usize,
    pub threshold: usize,
    pub password: String,
    pub encrypt: bool,
    pub encrypt_filename: bool,
}

#[derive(Debug, Clone, Default)]
pub struct BackupResult {
    pub meta_path: String,
    pub prefix: String,
    pub shards: usize,
}

/// 只读识别结果：选择 `.rsmeta` / `.rs.NNN` 后即可展示，不执行解密或恢复。
#[derive(Debug, Clone, Default)]
pub struct RestoreInfo {
    pub total: usize,
    pub threshold: usize,
    pub available: usize,
    pub encrypted: bool,
    pub encrypt_filename: bool,
    /// 隐藏文件名时为空；密码验证通过前不猜测。
    pub original_name: String,
    pub original_size: Option<u64>,
    pub meta_path: Option<String>,
    /// `rsmeta` | `embedded` | `header`
    pub meta_source: String,
    pub directory: String,
    /// 不影响“能否开始恢复”、但应在 UI 里提示的情况。
    pub warning: String,
}

// ---------------------------------------------------------------------------
// GF(2^8)
// ---------------------------------------------------------------------------

struct Gf {
    exp: [u8; 512],
    log: [u8; 256],
}

fn gf() -> &'static Gf {
    static TABLE: OnceLock<Gf> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut value = 1u32;
        for index in 0..255 {
            exp[index] = value as u8;
            log[value as usize] = index as u8;
            value <<= 1;
            if value & 0x100 != 0 {
                value ^= 0x11D;
            }
        }
        for index in 255..512 {
            exp[index] = exp[index - 255];
        }
        Gf { exp, log }
    })
}

fn gf_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let table = gf();
    table.exp[table.log[a as usize] as usize + table.log[b as usize] as usize]
}

fn gf_pow(a: u8, n: usize) -> u8 {
    if n == 0 {
        return 1;
    }
    if a == 0 {
        return 0;
    }
    let table = gf();
    table.exp[(table.log[a as usize] as usize * n) % 255]
}

fn gf_inv(a: u8) -> u8 {
    let table = gf();
    table.exp[(255 - table.log[a as usize] as usize) % 255]
}

fn vandermonde(rows: usize, cols: usize) -> Vec<Vec<u8>> {
    (0..rows)
        .map(|row| (0..cols).map(|col| gf_pow(row as u8, col)).collect())
        .collect()
}

fn mat_mul(a: &[Vec<u8>], b: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let n = a.len();
    let m = b.len();
    let p = b[0].len();
    let mut out = vec![vec![0u8; p]; n];
    for i in 0..n {
        for k in 0..m {
            let value = a[i][k];
            if value == 0 {
                continue;
            }
            for j in 0..p {
                if b[k][j] != 0 {
                    out[i][j] ^= gf_mul(value, b[k][j]);
                }
            }
        }
    }
    out
}

fn mat_inv(matrix: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, String> {
    let n = matrix.len();
    let mut aug: Vec<Vec<u8>> = matrix
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let mut line = row.clone();
            line.extend((0..n).map(|j| if i == j { 1 } else { 0 }));
            line
        })
        .collect();
    for col in 0..n {
        let mut pivot = None;
        for row in col..n {
            if aug[row][col] != 0 {
                pivot = Some(row);
                break;
            }
        }
        let pivot = pivot.ok_or("matrix is singular")?;
        aug.swap(col, pivot);
        let inverse = gf_inv(aug[col][col]);
        for value in aug[col].iter_mut() {
            *value = gf_mul(*value, inverse);
        }
        for row in 0..n {
            if row != col && aug[row][col] != 0 {
                let factor = aug[row][col];
                let source = aug[col].clone();
                for index in 0..2 * n {
                    if source[index] != 0 {
                        aug[row][index] ^= gf_mul(factor, source[index]);
                    }
                }
            }
        }
    }
    Ok(aug.into_iter().map(|row| row[n..].to_vec()).collect())
}

fn build_matrix(total: usize, data: usize) -> Result<Vec<Vec<u8>>, String> {
    let vm = vandermonde(total, data);
    let top: Vec<Vec<u8>> = vm[..data].to_vec();
    let top_inv = mat_inv(&top)?;
    Ok(mat_mul(&vm, &top_inv))
}

fn scale_vec(coef: u8, data: &[u8]) -> Vec<u8> {
    if coef == 0 {
        return vec![0u8; data.len()];
    }
    if coef == 1 {
        return data.to_vec();
    }
    data.iter().map(|value| gf_mul(coef, *value)).collect()
}

pub fn encode(data: &[u8], total: usize, threshold: usize) -> Result<Vec<Vec<u8>>, String> {
    if threshold == 0 || threshold > total {
        return Err("threshold 必须在 1..=shares 之间".into());
    }
    if data.is_empty() {
        return Ok(vec![Vec::new(); total]);
    }
    let shard_size = data.len().div_ceil(threshold);
    let mut padded = data.to_vec();
    padded.resize(shard_size * threshold, 0);
    let mut shards: Vec<Vec<u8>> = (0..threshold)
        .map(|index| padded[index * shard_size..(index + 1) * shard_size].to_vec())
        .collect();
    if total > threshold {
        let matrix = build_matrix(total, threshold)?;
        for row in threshold..total {
            let coefficients = &matrix[row];
            let mut acc = vec![0u8; shard_size];
            for (index, coef) in coefficients.iter().enumerate() {
                if *coef != 0 {
                    let scaled = scale_vec(*coef, &shards[index]);
                    for (target, value) in acc.iter_mut().zip(scaled.iter()) {
                        *target ^= *value;
                    }
                }
            }
            shards.push(acc);
        }
    }
    Ok(shards)
}

pub fn reconstruct(
    shards: &[Option<Vec<u8>>],
    total: usize,
    threshold: usize,
    payload_size: Option<usize>,
) -> Result<Vec<u8>, String> {
    let present: Vec<usize> = (0..total).filter(|index| shards[*index].is_some()).collect();
    if present.len() < threshold {
        return Err(format!(
            "分片不足：需要 {threshold} 份，只找到 {} 份",
            present.len()
        ));
    }
    let present: Vec<usize> = present.into_iter().take(threshold).collect();
    let matrix = build_matrix(total, threshold)?;
    let sub: Vec<Vec<u8>> = present.iter().map(|index| matrix[*index].clone()).collect();
    let inverse = mat_inv(&sub)?;
    let shard_size = shards[present[0]].as_ref().unwrap().len();
    let mut payload = Vec::with_capacity(shard_size * threshold);
    for row in inverse.iter() {
        let mut acc = vec![0u8; shard_size];
        for (position, index) in present.iter().enumerate() {
            if row[position] != 0 {
                let scaled = scale_vec(row[position], shards[*index].as_ref().unwrap());
                for (target, value) in acc.iter_mut().zip(scaled.iter()) {
                    *target ^= *value;
                }
            }
        }
        payload.extend_from_slice(&acc);
    }
    if let Some(size) = payload_size {
        payload.truncate(size);
    }
    Ok(payload)
}

// ---------------------------------------------------------------------------
// base64url（无填充）
// ---------------------------------------------------------------------------

const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let value = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64[(value >> 18) as usize & 63] as char);
        out.push(B64[(value >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(B64[(value >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(B64[value as usize & 63] as char);
        }
    }
    out
}

pub fn b64_decode(text: &str) -> Result<Vec<u8>, String> {
    let mut values = Vec::new();
    for ch in text.bytes() {
        let value = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            b'=' => continue,
            _ => return Err("非法 base64url 字符".into()),
        };
        values.push(value as u32);
    }
    let mut out = Vec::new();
    for chunk in values.chunks(4) {
        if chunk.len() < 2 {
            break;
        }
        let mut value = 0u32;
        for (index, item) in chunk.iter().enumerate() {
            value |= item << (18 - 6 * index);
        }
        out.push((value >> 16) as u8);
        if chunk.len() > 2 {
            out.push((value >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(value as u8);
        }
    }
    Ok(out)
}

fn random_bytes(len: usize) -> Result<Vec<u8>, String> {
    let mut buffer = vec![0u8; len];
    getrandom::getrandom(&mut buffer).map_err(|error| format!("随机数生成失败：{error}"))?;
    Ok(buffer)
}

// ---------------------------------------------------------------------------
// AES-256-GCM / scrypt
// ---------------------------------------------------------------------------

fn derive_key(password: &str, salt: &[u8], log_n: u8, r: u32, p: u32, key_len: usize) -> Result<Vec<u8>, String> {
    let params = scrypt::Params::new(log_n, r, p, key_len)
        .map_err(|error| format!("scrypt 参数无效：{error}"))?;
    let mut key = vec![0u8; key_len];
    scrypt::scrypt(password.as_bytes(), salt, &params, &mut key)
        .map_err(|error| format!("scrypt 派生失败：{error}"))?;
    Ok(key)
}

fn aes_encrypt(key: &[u8], plain: &[u8]) -> Result<Vec<u8>, String> {
    let cipher =
        Aes256Gcm::new_from_slice(key).map_err(|error| format!("AES 密钥无效：{error}"))?;
    let nonce = random_bytes(12)?;
    let body = cipher
        .encrypt(Nonce::from_slice(&nonce), plain)
        .map_err(|error| format!("AES 加密失败：{error}"))?;
    let mut out = nonce;
    out.extend_from_slice(&body);
    Ok(out)
}

fn aes_decrypt(key: &[u8], blob: &[u8]) -> Result<Vec<u8>, String> {
    if blob.len() < 12 + 16 {
        return Err("ciphertext too short".into());
    }
    let cipher =
        Aes256Gcm::new_from_slice(key).map_err(|error| format!("AES 密钥无效：{error}"))?;
    cipher
        .decrypt(Nonce::from_slice(&blob[..12]), &blob[12..])
        .map_err(|_| "密码不正确，或分片数据已损坏，无法解密文件内容".to_string())
}

// ---------------------------------------------------------------------------
// 分片与元数据
// ---------------------------------------------------------------------------

pub fn split_name(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | ' ') {
                '_'
            } else {
                ch
            }
        })
        .collect()
}

fn wrap_shard(
    batch: &[u8; 16],
    index: usize,
    total: usize,
    threshold: usize,
    data: &[u8],
    meta: Option<&[u8]>,
) -> Vec<u8> {
    let mut header = [0u8; SHARD_HEADER];
    header[0..4].copy_from_slice(SHARD_MAGIC);
    header[4] = 1;
    header[5..7].copy_from_slice(&(total as u16).to_be_bytes());
    header[7..9].copy_from_slice(&(threshold as u16).to_be_bytes());
    header[9..11].copy_from_slice(&(index as u16).to_be_bytes());
    header[11..27].copy_from_slice(batch);
    header[27..31].copy_from_slice(&(data.len() as u32).to_be_bytes());
    let mut out = header.to_vec();
    out.extend_from_slice(data);
    if let Some(blob) = meta {
        out.extend_from_slice(blob);
        out.extend_from_slice(&Sha256::digest(blob));
        out.extend_from_slice(&(blob.len() as u32).to_be_bytes());
        out.extend_from_slice(META_TRAILER_MAGIC);
    }
    out
}

fn read_embedded_meta(bytes: &[u8], data_size: usize) -> Option<Value> {
    let end = bytes.len();
    if end < SHARD_HEADER + data_size + META_TRAILER_OVERHEAD + 1 {
        return None;
    }
    if &bytes[end - 4..] != META_TRAILER_MAGIC {
        return None;
    }
    let meta_len = u32::from_be_bytes(bytes[end - 8..end - 4].try_into().ok()?) as usize;
    if meta_len == 0 || end < META_TRAILER_OVERHEAD + meta_len {
        return None;
    }
    let start = end - META_TRAILER_OVERHEAD - meta_len;
    if start < SHARD_HEADER + data_size {
        return None;
    }
    let blob = &bytes[start..start + meta_len];
    if Sha256::digest(blob)[..] != bytes[start + meta_len..start + meta_len + 32] {
        return None;
    }
    serde_json::from_slice(blob).ok()
}

#[derive(Debug, Clone)]
struct ShardHeader {
    index: usize,
    total: usize,
    threshold: usize,
    batch: [u8; 16],
    data: Vec<u8>,
    embedded: Option<Value>,
}

fn unwrap_shard(path: &Path) -> Result<ShardHeader, String> {
    let bytes = fs::read(path).map_err(|error| format!("读取分片失败：{error}"))?;
    if bytes.len() < SHARD_HEADER {
        return Err("unexpected EOF".into());
    }
    if &bytes[0..4] != SHARD_MAGIC {
        return Err("invalid shard magic".into());
    }
    let total = u16::from_be_bytes([bytes[5], bytes[6]]) as usize;
    let threshold = u16::from_be_bytes([bytes[7], bytes[8]]) as usize;
    let index = u16::from_be_bytes([bytes[9], bytes[10]]) as usize;
    let mut batch = [0u8; 16];
    batch.copy_from_slice(&bytes[11..27]);
    let data_size = u32::from_be_bytes(bytes[27..31].try_into().unwrap()) as usize;
    if bytes.len() < SHARD_HEADER + data_size {
        return Err("unexpected EOF".into());
    }
    Ok(ShardHeader {
        index,
        total,
        threshold,
        batch,
        data: bytes[SHARD_HEADER..SHARD_HEADER + data_size].to_vec(),
        embedded: read_embedded_meta(&bytes, data_size),
    })
}

pub fn meta_blob(meta: &Value) -> Vec<u8> {
    serde_json::to_vec(meta).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 备份
// ---------------------------------------------------------------------------

pub fn run_backup(
    options: &BackupOptions,
    log: &mut impl FnMut(String, u8),
) -> Result<BackupResult, String> {
    if !options.input.is_file() {
        return Err(format!("输入文件不存在：{}", options.input.display()));
    }
    if !(MIN_SHARES..=MAX_SHARES).contains(&options.shares) {
        return Err(format!("分片数必须在 {MIN_SHARES}..={MAX_SHARES} 之间"));
    }
    if options.threshold == 0 || options.threshold > options.shares {
        return Err("恢复阈值必须 >= 1 且 <= 分片数".into());
    }
    if options.encrypt && options.password.is_empty() {
        return Err("启用加密时必须填写密码。".into());
    }
    if options.encrypt_filename && !options.encrypt {
        return Err("加密文件名需要先启用加密。".into());
    }
    let parity = options.shares.saturating_sub(options.threshold);
    log(
        format!(
            "参数：{} 片 / 阈值 {}（冗余 {} 份，存储膨胀约 {:.2}x）",
            options.shares,
            options.threshold,
            parity,
            options.shares as f64 / options.threshold.max(1) as f64
        ),
        0,
    );
    if parity == 0 {
        log("警告：恢复阈值等于分片数，没有任何冗余；任意一片损坏都无法恢复。".into(), 2);
    }
    let plain = fs::read(&options.input).map_err(|error| format!("读取输入失败：{error}"))?;
    let out = if options.output.as_os_str().is_empty() {
        options
            .input
            .parent()
            .unwrap_or(Path::new("."))
            .to_path_buf()
    } else {
        options.output.clone()
    };
    fs::create_dir_all(&out).map_err(|error| format!("创建输出目录失败：{error}"))?;
    let original_name = options
        .input
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "backup".to_string());

    let mut salt = Vec::new();
    let mut master_key: Option<Vec<u8>> = None;
    let mut encrypted_name = String::new();
    let prefix;
    if options.encrypt {
        salt = random_bytes(16)?;
        log("派生密钥（scrypt N=32768，约 0.1-0.5 秒）...".into(), 0);
        master_key = Some(derive_key(
            &options.password,
            &salt,
            KDF_N,
            KDF_R,
            KDF_P,
            KDF_KEYLEN,
        )?);
        if options.encrypt_filename {
            encrypted_name = b64_encode(&aes_encrypt(
                master_key.as_ref().unwrap(),
                original_name.as_bytes(),
            )?);
            prefix = encrypted_name
                .chars()
                .map(|ch| match ch {
                    '/' => '_',
                    '+' => '-',
                    _ => ch,
                })
                .collect::<String>()
                .trim_end_matches('=')
                .to_string();
        } else {
            prefix = split_name(&original_name);
        }
    } else {
        prefix = split_name(&original_name);
    }

    let batch_vec = random_bytes(16)?;
    let mut batch = [0u8; 16];
    batch.copy_from_slice(&batch_vec);
    let payload = if let Some(key) = &master_key {
        aes_encrypt(key, &plain)?
    } else {
        plain.clone()
    };
    log(
        format!(
            "Reed-Solomon 编码：{} 字节 -> {} 份（任意 {} 份可恢复）...",
            payload.len(),
            options.shares,
            options.threshold
        ),
        0,
    );
    let shards = encode(&payload, options.shares, options.threshold)?;
    let meta = json!({
        "version": 2,
        "batch_id": b64_encode(&batch),
        "salt": b64_encode(&salt),
        "kdf": {"name": "scrypt", "n": 1u32 << KDF_N, "r": KDF_R, "p": KDF_P, "key_len": KDF_KEYLEN},
        "shares": options.shares,
        "threshold": options.threshold,
        "original_file_size": plain.len(),
        "encrypted_payload_size": payload.len(),
        "encrypted_file_name": encrypted_name,
        "prefix": prefix,
        "original_file_name": if options.encrypt && options.encrypt_filename { "" } else { &original_name },
        "encrypted": options.encrypt,
        "encrypt_file_name": options.encrypt && options.encrypt_filename,
    });
    let meta_path = out.join(format!("{prefix}.rsmeta"));
    let text = serde_json::to_string_pretty(&meta).map_err(|error| format!("序列化元数据失败：{error}"))?;
    fs::write(&meta_path, text).map_err(|error| format!("写入 rsmeta 失败：{error}"))?;
    let blob = meta_blob(&meta);
    for (index, shard) in shards.iter().enumerate() {
        let name = format!("{prefix}.rs.{:03}", index + 1);
        let wrapped = wrap_shard(&batch, index, options.shares, options.threshold, shard, Some(&blob));
        fs::write(out.join(name), wrapped).map_err(|error| format!("写分片失败：{error}"))?;
        if (index + 1) % (options.shares / 8).max(1) == 0 || index + 1 == options.shares {
            log(format!("  已写出分片 {}/{}", index + 1, options.shares), 0);
        }
    }
    log(format!("备份完成！元数据: {}", meta_path.display()), 1);
    Ok(BackupResult {
        meta_path: meta_path.to_string_lossy().to_string(),
        prefix,
        shards: options.shares,
    })
}

// ---------------------------------------------------------------------------
// 恢复
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct Group {
    total: usize,
    threshold: usize,
    shards: Vec<Option<Vec<u8>>>,
    count: usize,
    embedded: Option<Value>,
}

fn discover(input: &Path) -> Result<(Option<PathBuf>, String, PathBuf), String> {
    if !input.is_file() {
        return Err(format!("文件不存在：{}", input.display()));
    }
    let directory = input.parent().unwrap_or(Path::new(".")).to_path_buf();
    let base = input
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    if let Some(prefix) = base.strip_suffix(".rsmeta") {
        return Ok((Some(input.to_path_buf()), prefix.to_string(), directory));
    }
    let Some(position) = base.rfind(".rs.") else {
        return Err("请选择 .rs.NNN 分片或 .rsmeta 文件".into());
    };
    if !base[position + 4..].chars().all(|ch| ch.is_ascii_digit()) {
        return Err("请选择 .rs.NNN 分片或 .rsmeta 文件".into());
    }
    let prefix = base[..position].to_string();
    let meta = directory.join(format!("{prefix}.rsmeta"));
    Ok((meta.is_file().then_some(meta), prefix, directory))
}

fn collect_groups(prefix: &str, directory: &Path) -> HashMap<[u8; 16], Group> {
    let mut groups = HashMap::new();
    let Ok(entries) = fs::read_dir(directory) else {
        return groups;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    for name in names {
        let Some(rest) = name.strip_prefix(&format!("{prefix}.rs.")) else {
            continue;
        };
        if rest.is_empty() || !rest.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        let Ok(header) = unwrap_shard(&directory.join(&name)) else {
            continue;
        };
        if header.threshold == 0 || header.threshold > header.total {
            continue;
        }
        let group = groups.entry(header.batch).or_insert_with(|| Group {
            total: header.total,
            threshold: header.threshold,
            shards: vec![None; header.total],
            count: 0,
            embedded: None,
        });
        if group.total != header.total || group.threshold != header.threshold {
            continue;
        }
        if header.index < header.total && group.shards[header.index].is_none() {
            group.shards[header.index] = Some(header.data);
            group.count += 1;
        }
        if group.embedded.is_none() {
            if let Some(meta) = header.embedded {
                let same_batch = meta
                    .get("batch_id")
                    .and_then(|value| value.as_str())
                    .and_then(|value| b64_decode(value).ok())
                    .map(|value| value == header.batch)
                    .unwrap_or(false);
                if same_batch {
                    group.embedded = Some(meta);
                }
            }
        }
    }
    groups
}

fn meta_usize(meta: &Value, key: &str) -> Option<usize> {
    meta.get(key).and_then(|value| value.as_u64()).map(|value| value as usize)
}

/// 只读扫描用的分片组：不保留分片数据，避免 inspect 时把整份备份读进内存。
#[derive(Debug, Clone, Default)]
struct MetaGroup {
    total: usize,
    threshold: usize,
    present: Vec<bool>,
    count: usize,
    embedded: Option<Value>,
}

fn read_tail_meta(file: &mut fs::File, file_len: u64, data_size: usize) -> Option<Value> {
    let minimum = (SHARD_HEADER as u64)
        .checked_add(data_size as u64)?
        .checked_add(META_TRAILER_OVERHEAD as u64)?;
    if file_len < minimum {
        return None;
    }
    file.seek(SeekFrom::End(-8)).ok()?;
    let mut tail = [0u8; 8];
    file.read_exact(&mut tail).ok()?;
    if &tail[4..8] != META_TRAILER_MAGIC {
        return None;
    }
    let meta_len = u32::from_be_bytes(tail[0..4].try_into().ok()?) as usize;
    if meta_len == 0 {
        return None;
    }
    let trailer = (META_TRAILER_OVERHEAD as u64).checked_add(meta_len as u64)?;
    if file_len < trailer {
        return None;
    }
    let start = file_len - trailer;
    let data_end = (SHARD_HEADER as u64).checked_add(data_size as u64)?;
    if start < data_end {
        return None;
    }
    let mut rest = vec![0u8; meta_len + 32];
    file.seek(SeekFrom::Start(start)).ok()?;
    file.read_exact(&mut rest).ok()?;
    let blob = &rest[..meta_len];
    if Sha256::digest(blob)[..] != rest[meta_len..meta_len + 32] {
        return None;
    }
    serde_json::from_slice(blob).ok()
}

fn read_shard_meta(path: &Path) -> Result<(usize, usize, usize, [u8; 16], Option<Value>), String> {
    let mut file = fs::File::open(path).map_err(|error| format!("读取分片失败：{error}"))?;
    let file_len = file.metadata().map_err(|error| format!("读取分片信息失败：{error}"))?.len();
    let mut header = [0u8; SHARD_HEADER];
    file.read_exact(&mut header).map_err(|_| "unexpected EOF".to_string())?;
    if &header[0..4] != SHARD_MAGIC {
        return Err("invalid shard magic".into());
    }
    let total = u16::from_be_bytes([header[5], header[6]]) as usize;
    let threshold = u16::from_be_bytes([header[7], header[8]]) as usize;
    let index = u16::from_be_bytes([header[9], header[10]]) as usize;
    if total == 0 || threshold == 0 || threshold > total || index >= total {
        return Err("invalid shard header".into());
    }
    let mut batch = [0u8; 16];
    batch.copy_from_slice(&header[11..27]);
    let data_size = u32::from_be_bytes(header[27..31].try_into().unwrap()) as usize;
    let data_end = (SHARD_HEADER as u64)
        .checked_add(data_size as u64)
        .ok_or_else(|| "invalid shard size".to_string())?;
    if file_len < data_end {
        return Err("unexpected EOF".into());
    }
    let embedded = read_tail_meta(&mut file, file_len, data_size);
    Ok((index, total, threshold, batch, embedded))
}

fn collect_meta_groups(prefix: &str, directory: &Path) -> HashMap<[u8; 16], MetaGroup> {
    let mut groups = HashMap::new();
    let Ok(entries) = fs::read_dir(directory) else {
        return groups;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    for name in names {
        let Some(rest) = name.strip_prefix(&format!("{prefix}.rs.")) else {
            continue;
        };
        if rest.is_empty() || !rest.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        let Ok((index, total, threshold, batch, embedded)) = read_shard_meta(&directory.join(&name)) else {
            continue;
        };
        let group = groups.entry(batch).or_insert_with(|| MetaGroup {
            total,
            threshold,
            present: vec![false; total],
            count: 0,
            embedded: None,
        });
        if group.total != total || group.threshold != threshold {
            continue;
        }
        if !group.present[index] {
            group.present[index] = true;
            group.count += 1;
        }
        if group.embedded.is_none() {
            if let Some(meta) = embedded {
                let same_batch = meta
                    .get("batch_id")
                    .and_then(|value| value.as_str())
                    .and_then(|value| b64_decode(value).ok())
                    .map(|value| value == batch)
                    .unwrap_or(false);
                if same_batch {
                    group.embedded = Some(meta);
                }
            }
        }
    }
    groups
}

/// 选中文件后调用：只读 `.rsmeta` / 分片尾部元数据，返回可展示的恢复摘要。
/// 不派生密钥、不解密文件名，因此“隐藏文件名”时 `original_name` 为空。
pub fn inspect_restore(input: &Path) -> Result<RestoreInfo, String> {
    let (meta_path, prefix, directory) = discover(input)?;
    let external: Option<Value> = meta_path
        .as_ref()
        .and_then(|path| fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let mut warning = String::new();
    if meta_path.is_some() && external.is_none() {
        warning = "rsmeta 读取失败，已尝试分片内嵌元数据".into();
    }

    let groups = collect_meta_groups(&prefix, &directory);
    if groups.is_empty() {
        return Err(format!(
            "没有在所选目录找到可用分片。\n搜索目录：{}\n请确认分片文件名前缀一致（{prefix}.rs.NNN），且与所选文件在同一目录。",
            directory.display()
        ));
    }

    let embedded_ready = |group: &MetaGroup| group.embedded.is_some() && group.count >= group.threshold;
    let mut meta = external.clone();
    let mut chosen: Option<MetaGroup> = None;
    let mut source = "header";

    if let Some(external) = &external {
        let batch = external
            .get("batch_id")
            .and_then(|value| value.as_str())
            .and_then(|value| b64_decode(value).ok());
        if let Some(batch) = batch {
            let mut batch_key = [0u8; 16];
            let matched = batch.len() == 16 && {
                batch_key.copy_from_slice(&batch);
                true
            };
            if let Some(group) = matched.then(|| groups.get(&batch_key)).flatten() {
                let shares = meta_usize(external, "shares").unwrap_or(0);
                let threshold = meta_usize(external, "threshold").unwrap_or(0);
                if group.total == shares && group.threshold == threshold {
                    chosen = Some(group.clone());
                    source = "rsmeta";
                }
            }
        }
        if chosen.as_ref().map(|group| group.count < group.threshold).unwrap_or(false) {
            if let Some(alternative) = groups.values().find(|group| embedded_ready(group)) {
                chosen = Some(alternative.clone());
                meta = alternative.embedded.clone();
                source = "embedded";
                warning = "rsmeta 对应的分片不足，已改用另一组带内嵌元数据的分片".into();
            }
        }
        if chosen.is_none() {
            if let Some(alternative) = groups
                .values()
                .filter(|group| group.embedded.is_some())
                .max_by_key(|group| group.count)
            {
                chosen = Some(alternative.clone());
                meta = alternative.embedded.clone();
                source = "embedded";
                warning = "rsmeta 与分片不匹配，已改用分片内嵌元数据".into();
            } else {
                let shares = meta_usize(external, "shares").unwrap_or(0);
                let threshold = meta_usize(external, "threshold").unwrap_or(0);
                let candidate = groups
                    .values()
                    .filter(|group| group.total == shares && group.threshold == threshold)
                    .max_by_key(|group| group.count);
                chosen = candidate.cloned();
                if chosen.is_none() {
                    return Err(format!(
                        "所选目录的分片与 .rsmeta 不匹配：元数据为 {shares} 片 / 阈值 {threshold}。\n请确认 .rsmeta 与分片属于同一次备份。"
                    ));
                }
                source = "rsmeta";
            }
        }
    } else {
        let best = groups
            .values()
            .filter(|group| embedded_ready(group))
            .max_by_key(|group| (group.count, group.total));
        if let Some(group) = best {
            chosen = Some(group.clone());
            meta = group.embedded.clone();
            source = "embedded";
        } else if let Some(group) = groups
            .values()
            .filter(|group| group.embedded.is_some())
            .max_by_key(|group| group.count)
        {
            chosen = Some(group.clone());
            meta = group.embedded.clone();
            source = "embedded";
            warning = format!(
                "分片内嵌元数据存在，但可用分片不足（{}/{}）",
                group.count, group.threshold
            );
        }
    }

    let group = if let Some(group) = chosen {
        group
    } else {
        groups
            .values()
            .max_by_key(|group| (group.count, group.total))
            .cloned()
            .unwrap()
    };
    if source == "header" && warning.is_empty() {
        warning = "未找到 .rsmeta 或内嵌元数据，仅能读取分片头".into();
    }
    if group.count < group.threshold {
        let shortage = format!(
            "分片不足：需要 {} 份，只找到 {} 份",
            group.threshold, group.count
        );
        warning = if warning.is_empty() {
            shortage
        } else {
            format!("{warning}；{shortage}")
        };
    }

    let mut encrypted = false;
    let mut encrypt_filename = false;
    let mut original_name = String::new();
    let mut original_size = None;
    if let Some(meta) = &meta {
        encrypted = meta.get("encrypted").and_then(|value| value.as_bool()).unwrap_or(false);
        let version = meta.get("version").and_then(|value| value.as_u64()).unwrap_or(2);
        encrypt_filename = meta
            .get("encrypt_file_name")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
            || (version <= 1
                && meta
                    .get("encrypted_file_name")
                    .and_then(|value| value.as_str())
                    .map(|value| !value.is_empty())
                    .unwrap_or(false));
        if !encrypt_filename {
            original_name = meta
                .get("original_file_name")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .unwrap_or(prefix.as_str())
                .to_string();
        }
        original_size = meta.get("original_file_size").and_then(|value| value.as_u64());
    }

    Ok(RestoreInfo {
        total: group.total,
        threshold: group.threshold,
        available: group.count,
        encrypted,
        encrypt_filename,
        original_name,
        original_size,
        meta_path: meta_path.map(|path| path.to_string_lossy().to_string()),
        meta_source: source.to_string(),
        directory: directory.to_string_lossy().to_string(),
        warning,
    })
}

pub fn run_restore(
    input: &Path,
    password: &str,
    output: &Path,
    log: &mut impl FnMut(String, u8),
) -> Result<PathBuf, String> {
    let (meta_path, prefix, directory) = discover(input)?;
    let external: Option<Value> = meta_path
        .as_ref()
        .and_then(|path| fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    if meta_path.is_some() && external.is_none() {
        log("rsmeta 读取失败，尝试使用分片内嵌的元数据".into(), 2);
    }
    let groups = collect_groups(&prefix, &directory);
    if groups.is_empty() {
        return Err(format!(
            "没有在所选目录找到可用分片。\n搜索目录：{}\n请确认分片文件名前缀一致（{prefix}.rs.NNN），且与所选文件在同一目录。",
            directory.display()
        ));
    }

    let embedded_ready = |group: &Group| group.embedded.is_some() && group.count >= group.threshold;
    let mut meta = external.clone();
    let mut chosen: Option<Group> = None;

    if let Some(external) = &external {
        let batch = external
            .get("batch_id")
            .and_then(|value| value.as_str())
            .and_then(|value| b64_decode(value).ok());
        if let Some(batch) = batch {
            let mut batch_key = [0u8; 16];
            let matched = batch.len() == 16 && {
                batch_key.copy_from_slice(&batch);
                true
            };
            if let Some(group) = matched.then(|| groups.get(&batch_key)).flatten() {
                let shares = meta_usize(external, "shares").unwrap_or(0);
                let threshold = meta_usize(external, "threshold").unwrap_or(0);
                if group.total == shares && group.threshold == threshold {
                    chosen = Some(group.clone());
                }
            }
        }
        if chosen.as_ref().map(|group| group.count < group.threshold).unwrap_or(false) {
            if let Some(alternative) = groups.values().find(|group| embedded_ready(group)) {
                chosen = Some(alternative.clone());
                meta = alternative.embedded.clone();
                log("rsmeta 对应的分片不足，改用另一组带内嵌元数据的分片".into(), 2);
            }
        }
        if chosen.is_none() {
            if let Some(alternative) = groups
                .values()
                .filter(|group| group.embedded.is_some())
                .max_by_key(|group| group.count)
            {
                chosen = Some(alternative.clone());
                meta = alternative.embedded.clone();
                log("rsmeta 与分片不匹配，改用分片内嵌的元数据".into(), 2);
            } else {
                let shares = meta_usize(external, "shares").unwrap_or(0);
                let threshold = meta_usize(external, "threshold").unwrap_or(0);
                let candidate = groups
                    .values()
                    .filter(|group| group.total == shares && group.threshold == threshold)
                    .max_by_key(|group| group.count);
                chosen = candidate.cloned();
                if chosen.is_none() {
                    return Err(format!(
                        "所选目录的分片与 .rsmeta 不匹配：元数据为 {shares} 片 / 阈值 {threshold}。\n请确认 .rsmeta 与分片属于同一次备份。"
                    ));
                }
            }
        }
    } else {
        let best = groups
            .values()
            .filter(|group| embedded_ready(group))
            .max_by_key(|group| (group.count, group.total));
        if let Some(group) = best {
            chosen = Some(group.clone());
            meta = group.embedded.clone();
            log(
                format!(
                    "未找到 .rsmeta，使用分片内嵌元数据（{} 片 / 阈值 {}）",
                    group.total, group.threshold
                ),
                0,
            );
        } else if let Some(group) = groups
            .values()
            .filter(|group| group.embedded.is_some())
            .max_by_key(|group| (group.count, group.total))
        {
            chosen = Some(group.clone());
            meta = group.embedded.clone();
            log(
                format!(
                    "分片内嵌元数据存在，但可用分片不足（{}/{}）",
                    group.count, group.threshold
                ),
                2,
            );
        }
    }

    let group = if let Some(group) = chosen {
        group
    } else {
        groups
            .values()
            .max_by_key(|group| (group.count, group.total))
            .cloned()
            .unwrap()
    };

    let total = group.total;
    let threshold = group.threshold;
    let available = group.count;
    log(format!("找到 {available} 份可用分片（需要 {threshold} 份）"), 0);
    if available < threshold {
        let present: Vec<String> = (1..=total)
            .filter(|index| group.shards[*index - 1].is_some())
            .map(|index| index.to_string())
            .collect();
        let missing: Vec<String> = (1..=total)
            .filter(|index| group.shards[*index - 1].is_none())
            .map(|index| index.to_string())
            .collect();
        return Err(format!(
            "分片不足：需要 {threshold} 份，只找到 {available} 份\n已有分片：{}\n缺少分片：{}\n搜索目录：{}\n只在所选分片所在目录查找；请把缺少的分片放到该目录后重试。",
            present.join(", "),
            missing.join(", "),
            directory.display()
        ));
    }

    let mut key: Option<Vec<u8>> = None;
    let mut encrypted = false;
    let mut original_name = prefix.clone();
    let mut payload_size = None;
    if let Some(meta) = &meta {
        encrypted = meta.get("encrypted").and_then(|value| value.as_bool()).unwrap_or(false);
        let version = meta.get("version").and_then(|value| value.as_u64()).unwrap_or(2);
        let encrypt_name = meta
            .get("encrypt_file_name")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
            || (version <= 1
                && meta
                    .get("encrypted_file_name")
                    .and_then(|value| value.as_str())
                    .map(|value| !value.is_empty())
                    .unwrap_or(false));
        if encrypted {
            log(
                format!(
                    "该备份已加密{}，需要密码。",
                    if encrypt_name { "，文件名也已加密" } else { "" }
                ),
                0,
            );
            if password.is_empty() {
                return Err(
                    "该备份已加密，请先输入密码再恢复。\n如果忘记密码，加密备份将无法恢复。".into(),
                );
            }
            let salt = meta
                .get("salt")
                .and_then(|value| value.as_str())
                .map(b64_decode)
                .transpose()?
                .unwrap_or_default();
            let kdf = meta.get("kdf");
            let n = kdf
                .and_then(|value| value.get("n"))
                .and_then(|value| value.as_u64())
                .unwrap_or(1 << KDF_N);
            let log_n = (63 - n.leading_zeros()).min(63) as u8;
            let r = kdf
                .and_then(|value| value.get("r"))
                .and_then(|value| value.as_u64())
                .unwrap_or(KDF_R as u64) as u32;
            let p = kdf
                .and_then(|value| value.get("p"))
                .and_then(|value| value.as_u64())
                .unwrap_or(KDF_P as u64) as u32;
            let key_len = kdf
                .and_then(|value| value.get("key_len"))
                .and_then(|value| value.as_u64())
                .unwrap_or(KDF_KEYLEN as u64) as usize;
            log("派生密钥（scrypt）...".into(), 0);
            let derived = derive_key(password, &salt, log_n, r, p, key_len)?;
            if encrypt_name {
                let encrypted_name = meta
                    .get("encrypted_file_name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let blob = b64_decode(encrypted_name)?;
                original_name = String::from_utf8(
                    aes_decrypt(&derived, &blob).map_err(|_| {
                        "密码不正确，无法解密备份的文件名。\n请确认密码与备份时完全一致（区分大小写）。"
                            .to_string()
                    })?,
                )
                .map_err(|_| "解密出的文件名不是合法 UTF-8".to_string())?;
            } else {
                original_name = meta
                    .get("original_file_name")
                    .and_then(|value| value.as_str())
                    .filter(|value| !value.is_empty())
                    .unwrap_or(prefix.as_str())
                    .to_string();
            }
            key = Some(derived);
        } else {
            original_name = meta
                .get("original_file_name")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .unwrap_or(prefix.as_str())
                .to_string();
        }
        payload_size = meta_usize(meta, "encrypted_payload_size");
        let shares = meta_usize(meta, "shares").unwrap_or(total);
        let meta_threshold = meta_usize(meta, "threshold").unwrap_or(threshold);
        if shares != total || meta_threshold != threshold {
            return Err(format!(
                "分片与元数据不匹配：元数据为 {shares} 片 / 阈值 {meta_threshold}，当前分片组为 {total} 片 / 阈值 {threshold}。\n请确认所选分片与 .rsmeta 属于同一次备份。"
            ));
        }
    } else {
        log(
            format!("未找到 .rsmeta，分片也未内嵌元数据，按分片头信息恢复（{total} 片 / 阈值 {threshold}）"),
            0,
        );
        log(
            "注意：仅凭分片头无法判断原始大小、原始文件名与是否加密；若备份时启用了加密，需要含内嵌元数据的新分片或找回 rsmeta 才能解密。"
                .into(),
            2,
        );
    }

    let payload = reconstruct(&group.shards, total, threshold, payload_size)?;
    let mut plain = if encrypted {
        match key.as_ref() {
            Some(key) => aes_decrypt(key, &payload)?,
            None => return Err("缺少解密密钥".into()),
        }
    } else {
        payload
    };
    if let Some(meta) = &meta {
        if let Some(size) = meta_usize(meta, "original_file_size") {
            plain.truncate(size);
        }
    } else {
        let trimmed = plain
            .iter()
            .rposition(|value| *value != 0)
            .map(|index| index + 1)
            .unwrap_or(0);
        plain.truncate(trimmed);
    }

    let out_dir = if output.as_os_str().is_empty() {
        directory.join("rebuild")
    } else {
        output.to_path_buf()
    };
    fs::create_dir_all(&out_dir).map_err(|error| format!("创建输出目录失败：{error}"))?;
    let mut dest = out_dir.join(&original_name);
    if fsops::path_exists(&dest) {
        let stem = dest
            .file_stem()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        let ext = dest
            .extension()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        for index in 1..10_000 {
            let candidate = if ext.is_empty() {
                out_dir.join(format!("{stem}_{index}"))
            } else {
                out_dir.join(format!("{stem}_{index}.{ext}"))
            };
            if !fsops::path_exists(&candidate) {
                dest = candidate;
                break;
            }
        }
    }
    fs::write(&dest, &plain).map_err(|error| format!("写入恢复文件失败：{error}"))?;
    log(format!("恢复完成：{}", dest.display()), 1);
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ft-rs-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trips_any_threshold_shards() {
        let data: Vec<u8> = (0..10_000u32).map(|value| (value % 251) as u8).collect();
        let shards = encode(&data, 8, 5).unwrap();
        assert_eq!(shards.len(), 8);
        // 故意丢掉 3 份（只剩 5 份）
        let mut available: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
        available[1] = None;
        available[4] = None;
        available[7] = None;
        let restored = reconstruct(&available, 8, 5, Some(data.len())).unwrap();
        assert_eq!(restored, data);
    }

    #[test]
    fn shard_header_matches_python_layout() {
        let batch = [7u8; 16];
        let wrapped = wrap_shard(&batch, 2, 8, 5, b"abcd", Some(b"{}"));
        assert_eq!(&wrapped[0..4], b"RSBK");
        assert_eq!(wrapped[4], 1);
        assert_eq!(u16::from_be_bytes([wrapped[5], wrapped[6]]), 8);
        assert_eq!(u16::from_be_bytes([wrapped[7], wrapped[8]]), 5);
        assert_eq!(u16::from_be_bytes([wrapped[9], wrapped[10]]), 2);
        assert_eq!(&wrapped[11..27], &batch);
        assert_eq!(u32::from_be_bytes(wrapped[27..31].try_into().unwrap()), 4);
        assert_eq!(&wrapped[31..35], b"abcd");
    }

    #[test]
    fn base64url_round_trip_without_padding() {
        for sample in [b"".as_slice(), b"a", b"ab", b"abc", b"\xff\x00\xfe"] {
            let encoded = b64_encode(sample);
            assert!(!encoded.contains('='));
            assert_eq!(b64_decode(&encoded).unwrap(), sample);
        }
    }

    #[test]
    fn backup_and_restore_without_password() {
        let dir = temp_dir("plain");
        fs::write(dir.join("hello.bin"), b"hello world").unwrap();
        let backup = run_backup(
            &BackupOptions {
                input: dir.join("hello.bin"),
                output: dir.join("out"),
                shares: 5,
                threshold: 3,
                password: String::new(),
                encrypt: false,
                encrypt_filename: false,
            },
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(backup.shards, 5);
        assert!(Path::new(&backup.meta_path).is_file());
        let restored = run_restore(
            &Path::new(&backup.meta_path),
            "",
            &dir.join("restore"),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(fs::read(restored).unwrap(), b"hello world");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn restores_without_rsmeta_from_embedded_metadata() {
        let dir = temp_dir("no-meta");
        fs::write(dir.join("hello.bin"), b"embedded meta").unwrap();
        let backup = run_backup(
            &BackupOptions {
                input: dir.join("hello.bin"),
                output: dir.join("out"),
                shares: 5,
                threshold: 3,
                password: String::new(),
                encrypt: false,
                encrypt_filename: false,
            },
            &mut |_, _| {},
        )
        .unwrap();
        let shard = dir.join("out").join(format!("{}.rs.001", backup.prefix));
        assert!(shard.is_file(), "shard missing: {}", shard.display());
        fs::remove_file(&backup.meta_path).unwrap();
        let restored = run_restore(&shard, "", &dir.join("restore"), &mut |_, _| {}).unwrap();
        assert_eq!(fs::read(restored).unwrap(), b"embedded meta");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn encrypted_restore_without_rsmeta_uses_embedded_metadata() {
        let dir = temp_dir("no-meta-enc");
        fs::write(dir.join("secret.bin"), b"embedded secret").unwrap();
        let backup = run_backup(
            &BackupOptions {
                input: dir.join("secret.bin"),
                output: dir.join("out"),
                shares: 5,
                threshold: 3,
                password: "pw456".into(),
                encrypt: true,
                encrypt_filename: true,
            },
            &mut |_, _| {},
        )
        .unwrap();
        let shard = dir.join("out").join(format!("{}.rs.001", backup.prefix));
        assert!(shard.is_file(), "shard missing: {}", shard.display());
        fs::remove_file(&backup.meta_path).unwrap();
        let restored = run_restore(&shard, "pw456", &dir.join("restore"), &mut |_, _| {}).unwrap();
        assert_eq!(fs::read(restored).unwrap(), b"embedded secret");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn encrypted_backup_requires_password() {
        let dir = temp_dir("enc");
        fs::write(dir.join("secret.bin"), b"top secret").unwrap();
        let backup = run_backup(
            &BackupOptions {
                input: dir.join("secret.bin"),
                output: dir.join("out"),
                shares: 3,
                threshold: 2,
                password: "pw123".into(),
                encrypt: true,
                encrypt_filename: true,
            },
            &mut |_, _| {},
        )
        .unwrap();
        let shard = Path::new(&backup.meta_path);
        assert!(run_restore(shard, "", &dir.join("r1"), &mut |_, _| {}).is_err());
        let restored = run_restore(shard, "pw123", &dir.join("r2"), &mut |_, _| {}).unwrap();
        assert_eq!(fs::read(restored).unwrap(), b"top secret");
        let _ = fs::remove_dir_all(dir);
    }
}
