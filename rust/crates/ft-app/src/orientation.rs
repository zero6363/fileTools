//! ⑩ 视频横竖屏识别：只读容器头判断宽高，不调用 ffmpeg。
//!
//! 支持 MP4/MOV、MKV/WebM、AVI、FLV、ASF/WMV、MPEG-TS、MPEG-PS。
//! 判定与 Python 版一致：宽 > 高 = 横屏，高 > 宽 = 竖屏，相等/识别不出 = 未识别。

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use crate::fsops;

const MP4_EXTS: &[&str] = &["mp4", "m4v", "mov", "3gp", "3g2", "f4v", "m4a", "m4b"];
const MKV_EXTS: &[&str] = &["mkv", "webm", "mka"];
const AVI_EXTS: &[&str] = &["avi", "divx"];
const ASF_EXTS: &[&str] = &["wmv", "asf", "wma"];
const FLV_EXTS: &[&str] = &["flv"];
const TS_EXTS: &[&str] = &["ts", "mts", "m2ts", "tp", "trp"];
const PS_EXTS: &[&str] = &["mpg", "mpeg", "vob", "ps", "m2v", "mpv", "dat"];

const TS_MAX_READ: u64 = 24 << 20;
const MKV_PREFIX: u64 = 8 << 20;
const PS_PREFIX: u64 = 8 << 20;
const FLV_PREFIX: u64 = 4 << 20;

fn ext_lower(path: &Path) -> String {
    path.extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// 校验宽高范围（与 Python `probe_video_size` 的兜底一致）。
fn accept(size: Option<(u32, u32)>) -> Option<(u32, u32)> {
    match size {
        Some((w, h)) if (16..=16384).contains(&w) && (16..=16384).contains(&h) => Some((w, h)),
        _ => None,
    }
}

fn be32(data: &[u8], pos: usize) -> u32 {
    u32::from_be_bytes([
        data[pos],
        data[pos + 1],
        data[pos + 2],
        data[pos + 3],
    ])
}

fn be64(data: &[u8], pos: usize) -> u64 {
    u64::from_be_bytes([
        data[pos],
        data[pos + 1],
        data[pos + 2],
        data[pos + 3],
        data[pos + 4],
        data[pos + 5],
        data[pos + 6],
        data[pos + 7],
    ])
}

// ---------------------------------------------------------------------------
// MP4 / MOV
// ---------------------------------------------------------------------------

struct Mp4Box {
    kind: [u8; 4],
    data_start: u64,
    data_end: u64,
}

fn iter_mp4_boxes(file: &mut File, start: u64, end: u64) -> Vec<Mp4Box> {
    let mut boxes = Vec::new();
    let mut pos = start;
    while pos + 8 <= end {
        if file.seek(SeekFrom::Start(pos)).is_err() {
            break;
        }
        let mut head = [0u8; 8];
        if file.read_exact(&mut head).is_err() {
            break;
        }
        let mut size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as u64;
        let mut header = 8u64;
        if size == 1 {
            let mut ext = [0u8; 8];
            if file.read_exact(&mut ext).is_err() {
                break;
            }
            size = u64::from_be_bytes(ext);
            header = 16;
        } else if size == 0 {
            size = end - pos;
        }
        if size < header {
            break;
        }
        boxes.push(Mp4Box {
            kind: [head[4], head[5], head[6], head[7]],
            data_start: pos + header,
            data_end: pos + size,
        });
        pos += size;
    }
    boxes
}

fn mp4_children(file: &mut File, start: u64, end: u64, path: &[[u8; 4]]) -> Vec<(u64, u64)> {
    let mut level = vec![(start, end)];
    for name in path {
        let mut next = Vec::new();
        for (s, e) in &level {
            for item in iter_mp4_boxes(file, *s, *e) {
                if &item.kind == name {
                    next.push((item.data_start, item.data_end));
                }
            }
        }
        if next.is_empty() {
            return Vec::new();
        }
        level = next;
    }
    level
}

fn mp4_size(file: &mut File, filesize: u64) -> Option<(u32, u32)> {
    for (trak_start, trak_end) in mp4_children(file, 0, filesize, &[*b"moov", *b"trak"]) {
        let mut is_video = false;
        for (hs, he) in mp4_children(file, trak_start, trak_end, &[*b"mdia", *b"hdlr"]) {
            let mut data = vec![0u8; ((he - hs).min(24)) as usize];
            if file.seek(SeekFrom::Start(hs)).is_ok() && file.read_exact(&mut data).is_ok() {
                if data.len() >= 12 && &data[8..12] == b"vide" {
                    is_video = true;
                    break;
                }
            }
        }
        if !is_video {
            continue;
        }
        for (ks, ke) in mp4_children(file, trak_start, trak_end, &[*b"tkhd"]) {
            let mut data = vec![0u8; (ke - ks) as usize];
            if file.seek(SeekFrom::Start(ks)).is_err() || file.read_exact(&mut data).is_err() {
                continue;
            }
            if data.len() < 8 {
                continue;
            }
            let off = if data[0] == 1 {
                4 + 8 + 8 + 4 + 4 + 8 + 8 + 2 + 2 + 2 + 2 + 36
            } else {
                4 + 4 + 4 + 4 + 4 + 4 + 8 + 2 + 2 + 2 + 2 + 36
            };
            if data.len() < off + 8 {
                continue;
            }
            let w = be32(&data, off) >> 16;
            let h = be32(&data, off + 4) >> 16;
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// MKV / WebM（EBML）
// ---------------------------------------------------------------------------

/// 返回 (value, next_pos, length)；找不到返回 None。
fn ebml_head(buf: &[u8], mut pos: usize, keep_marker: bool) -> Option<(u64, usize, usize)> {
    if pos >= buf.len() {
        return None;
    }
    let first = buf[pos];
    let mut length = 1usize;
    let mut mask = 0x80u8;
    while length <= 8 && (first & mask) == 0 {
        length += 1;
        mask >>= 1;
    }
    if length > 8 || pos + length > buf.len() {
        return None;
    }
    let mut value = if keep_marker {
        first as u64
    } else {
        (first & (mask.wrapping_sub(1))) as u64
    };
    pos += 1;
    for _ in 1..length {
        value = (value << 8) | buf[pos] as u64;
        pos += 1;
    }
    Some((value, pos, length))
}

fn ebml_children(buf: &[u8], start: usize, end: usize) -> Vec<(u64, usize, usize)> {
    let mut result = Vec::new();
    let mut pos = start;
    let limit = end.min(buf.len());
    while pos + 1 < limit {
        let Some((id, next, _)) = ebml_head(buf, pos, true) else {
            break;
        };
        let Some((size, data_start, size_len)) = ebml_head(buf, next, false) else {
            break;
        };
        let unknown = size >= (1u64 << (7 * size_len)) - 1;
        let data_end = if unknown {
            buf.len()
        } else {
            (data_start as u64 + size) as usize
        };
        result.push((id, data_start, data_end.min(buf.len())));
        if unknown {
            break;
        }
        pos = data_end;
    }
    result
}

fn mkv_size(buf: &[u8]) -> Option<(u32, u32)> {
    let (_, pos, _) = ebml_head(buf, 0, true)?;
    let (size, pos, _) = ebml_head(buf, pos, false)?;
    let pos = pos + size as usize;
    let (seg_id, pos, _) = ebml_head(buf, pos, true)?;
    if seg_id != 0x1A45_DFA3 {
        return None;
    }
    let (_, body, _) = ebml_head(buf, pos, false)?;
    for (id, ds, de) in ebml_children(buf, body, buf.len()) {
        if id != 0x1654_AE6B {
            continue;
        }
        for (track_id, ts, te) in ebml_children(buf, ds, de) {
            if track_id != 0xAE {
                continue;
            }
            let mut track_type: Option<u64> = None;
            let mut width = None;
            let mut height = None;
            for (cid, cds, cde) in ebml_children(buf, ts, te) {
                match cid {
                    0x83 => track_type = Some(be_bytes(&buf[cds..cde])),
                    0xE0 => {
                        for (vid, vds, vde) in ebml_children(buf, cds, cde) {
                            match vid {
                                0xB0 => width = Some(be_bytes(&buf[vds..vde])),
                                0xBA => height = Some(be_bytes(&buf[vds..vde])),
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
            if track_type == Some(1) && width.unwrap_or(0) > 0 && height.unwrap_or(0) > 0 {
                return Some((width.unwrap() as u32, height.unwrap() as u32));
            }
        }
    }
    None
}

fn be_bytes(data: &[u8]) -> u64 {
    data.iter()
        .take(8)
        .fold(0u64, |accumulator, byte| (accumulator << 8) | *byte as u64)
}

// ---------------------------------------------------------------------------
// AVI（RIFF）
// ---------------------------------------------------------------------------

fn avi_size(file: &mut File, filesize: u64) -> Option<(u32, u32)> {
    let mut head = [0u8; 12];
    if file.seek(SeekFrom::Start(0)).is_err() || file.read_exact(&mut head).is_err() {
        return None;
    }
    if &head[0..4] != b"RIFF" || &head[8..12] != b"AVI " {
        return None;
    }
    let riff_size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as u64;
    avi_walk(file, 12, (8 + riff_size).min(filesize), 0)
}

fn avi_walk(file: &mut File, mut pos: u64, end: u64, depth: usize) -> Option<(u32, u32)> {
    if depth > 4 {
        return None;
    }
    while pos + 8 <= end {
        if file.seek(SeekFrom::Start(pos)).is_err() {
            return None;
        }
        let mut head = [0u8; 8];
        if file.read_exact(&mut head).is_err() {
            return None;
        }
        let cid = [head[0], head[1], head[2], head[3]];
        let csize = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as u64;
        if &cid == b"avih" {
            let mut data = [0u8; 40];
            if file.read_exact(&mut data).is_ok() {
                let w = u32::from_le_bytes([data[32], data[33], data[34], data[35]]);
                let h = u32::from_le_bytes([data[36], data[37], data[38], data[39]]);
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
        } else if &cid == b"LIST" && csize >= 4 {
            let mut kind = [0u8; 4];
            if file.read_exact(&mut kind).is_ok() && &kind == b"hdrl" {
                if let Some(size) = avi_walk(file, pos + 12, pos + 8 + csize, depth + 1) {
                    return Some(size);
                }
            }
        }
        pos += 8 + csize + (csize & 1);
    }
    None
}

// ---------------------------------------------------------------------------
// ASF / WMV
// ---------------------------------------------------------------------------

const ASF_HEADER: [u8; 16] = [
    0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11, 0xa6, 0xd9, 0x00, 0xaa, 0x00, 0x62, 0xce, 0x6c,
];
const ASF_VIDEO: [u8; 16] = [
    0xc0, 0xef, 0x19, 0xbc, 0x4d, 0x5b, 0xcf, 0x11, 0xa8, 0xfd, 0x00, 0x80, 0x5f, 0x5c, 0x44, 0x2b,
];

fn asf_size(file: &mut File, filesize: u64) -> Option<(u32, u32)> {
    let mut head = [0u8; 30];
    if file.seek(SeekFrom::Start(0)).is_err() || file.read_exact(&mut head).is_err() {
        return None;
    }
    if head[0..16] != ASF_HEADER {
        return None;
    }
    let header_size = u64::from_le_bytes(head[16..24].try_into().ok()?);
    let count = u32::from_le_bytes(head[24..28].try_into().ok()?);
    let end = if header_size > 30 {
        header_size.min(filesize)
    } else {
        filesize
    };
    let mut pos = 30u64;
    for _ in 0..(count + 4) {
        if pos + 24 > end {
            break;
        }
        if file.seek(SeekFrom::Start(pos)).is_err() {
            break;
        }
        let mut object = [0u8; 24];
        if file.read_exact(&mut object).is_err() {
            break;
        }
        let size = u64::from_le_bytes(object[16..24].try_into().ok()?);
        if size < 24 {
            break;
        }
        if object[0..16]
            == [
                0x91, 0x07, 0xdc, 0xb7, 0xb7, 0xa9, 0xcf, 0x11, 0x8e, 0xe6, 0x00, 0xc0, 0x0c, 0x20,
                0x53, 0x65,
            ]
        {
            let mut data = vec![0u8; ((size - 24).min(4096)) as usize];
            if file.read_exact(&mut data).is_ok() && data.len() >= 16 && data[0..16] == ASF_VIDEO {
                let base = 16 + 16 + 8 + 4 + 4 + 2 + 4;
                if data.len() >= base + 12 {
                    let w = u32::from_le_bytes(data[base + 4..base + 8].try_into().ok()?);
                    let h = u32::from_le_bytes(data[base + 8..base + 12].try_into().ok()?);
                    if w > 0 && h > 0 {
                        return Some((w, h));
                    }
                }
            }
        }
        pos += size;
    }
    None
}

// ---------------------------------------------------------------------------
// FLV（onMetaData）
// ---------------------------------------------------------------------------

fn flv_size(file: &mut File, filesize: u64) -> Option<(u32, u32)> {
    let mut head = [0u8; 13];
    if file.seek(SeekFrom::Start(0)).is_err() || file.read_exact(&mut head).is_err() {
        return None;
    }
    if &head[0..3] != b"FLV" {
        return None;
    }
    let mut pos = 13u64;
    let end = filesize.min(FLV_PREFIX);
    while pos + 11 <= end {
        if file.seek(SeekFrom::Start(pos)).is_err() {
            break;
        }
        let mut tag = [0u8; 11];
        if file.read_exact(&mut tag).is_err() {
            break;
        }
        let kind = tag[0];
        let size = ((tag[1] as u32) << 16) | ((tag[2] as u32) << 8) | tag[3] as u32;
        if size == 0 {
            break;
        }
        if kind == 18 {
            let mut data = vec![0u8; size as usize];
            if file.read_exact(&mut data).is_ok() {
                if let Some(result) = flv_meta_size(&data) {
                    return Some(result);
                }
            }
        }
        pos += 11 + size as u64 + 4;
    }
    None
}

fn flv_meta_size(data: &[u8]) -> Option<(u32, u32)> {
    let read_str = |pos: usize| -> Option<(&[u8], usize)> {
        if pos + 3 > data.len() || data[pos] != 0x02 {
            return None;
        }
        let len = ((data[pos + 1] as usize) << 8) | data[pos + 2] as usize;
        let start = pos + 3;
        if start + len > data.len() {
            return None;
        }
        Some((&data[start..start + len], start + len))
    };
    let (name, mut pos) = read_str(0)?;
    if name != b"onMetaData" || pos >= data.len() || data[pos] != 0x08 {
        return None;
    }
    pos += 1;
    if pos + 4 > data.len() {
        return None;
    }
    let count = be32(data, pos);
    pos += 4;
    let mut width = None;
    let mut height = None;
    for _ in 0..count.min(256) {
        if pos + 3 > data.len() || data[pos] != 0x02 {
            break;
        }
        let len = ((data[pos + 1] as usize) << 8) | data[pos + 2] as usize;
        pos += 3;
        if pos + len > data.len() {
            break;
        }
        let key = &data[pos..pos + len];
        pos += len;
        if pos >= data.len() {
            break;
        }
        let kind = data[pos];
        pos += 1;
        match kind {
            0x00 => {
                if pos + 8 > data.len() {
                    break;
                }
                let value = f64::from_be_bytes(data[pos..pos + 8].try_into().ok()?);
                pos += 8;
                if key == b"width" {
                    width = Some(value as u32);
                } else if key == b"height" {
                    height = Some(value as u32);
                }
            }
            0x01 => pos += 1,
            0x02 => {
                let (_, next) = read_str(pos)?;
                pos = next;
            }
            0x04 => pos += 8,
            _ => break,
        }
        if let (Some(w), Some(h)) = (width, height) {
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// MPEG-TS（H.264 / HEVC SPS）
// ---------------------------------------------------------------------------

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos >> 3)?;
        let bit = (byte >> (7 - (self.pos & 7))) & 1;
        self.pos += 1;
        Some(bit as u32)
    }

    fn u(&mut self, bits: usize) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..bits {
            value = (value << 1) | self.bit()?;
        }
        Some(value)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 32 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        Some((1u32 << zeros) - 1 + self.u(zeros)?)
    }

    fn se(&mut self) -> Option<i32> {
        let value = self.ue()? as i32;
        Some(if value & 1 == 1 {
            (value + 1) >> 1
        } else {
            -(value >> 1)
        })
    }
}

fn skip_scaling_list(reader: &mut BitReader, size: usize) -> Option<()> {
    let mut last = 8i32;
    let mut next = 8i32;
    for _ in 0..size {
        if next != 0 {
            let delta = reader.se()?;
            next = (last + delta + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

fn parse_h264_sps(rbsp: &[u8]) -> Option<(u32, u32)> {
    let mut reader = BitReader::new(rbsp);
    let profile = reader.u(8)?;
    reader.u(8)?;
    reader.u(8)?;
    reader.ue()?;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        let chroma = reader.ue()?;
        if chroma == 3 {
            reader.u(1)?;
        }
        reader.ue()?;
        reader.ue()?;
        reader.u(1)?;
        if reader.u(1)? == 1 {
            let count = if chroma == 3 { 12 } else { 8 };
            for index in 0..count {
                if reader.u(1)? == 1 {
                    skip_scaling_list(&mut reader, if index < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    reader.ue()?;
    let poc = reader.ue()?;
    if poc == 0 {
        reader.ue()?;
    } else if poc == 1 {
        reader.u(1)?;
        reader.se()?;
        reader.se()?;
        for _ in 0..reader.ue()? {
            reader.se()?;
        }
    }
    reader.ue()?;
    reader.u(1)?;
    let width_mbs = reader.ue()? + 1;
    let height_map = reader.ue()? + 1;
    let frame_only = reader.u(1)?;
    let width = width_mbs * 16;
    let height = height_map * 16 * if frame_only == 1 { 1 } else { 2 };
    Some((width, height))
}

fn parse_hevc_sps(rbsp: &[u8]) -> Option<(u32, u32)> {
    let mut reader = BitReader::new(rbsp);
    reader.u(4)?;
    let max_sub = reader.u(3)? as usize;
    reader.u(1)?;
    reader.u(2)?;
    reader.u(1)?;
    reader.u(5)?;
    reader.u(32)?;
    reader.u(1)?;
    reader.u(1)?;
    reader.u(1)?;
    reader.u(1)?;
    reader.u(43)?;
    reader.u(1)?;
    reader.u(8)?;
    if max_sub > 0 {
        let mut profile = Vec::new();
        let mut level = Vec::new();
        for _ in 0..max_sub {
            profile.push(reader.u(1)?);
            level.push(reader.u(1)?);
        }
        for _ in 0..(8 - max_sub) {
            reader.u(2)?;
        }
        for index in 0..max_sub {
            if profile[index] == 1 {
                reader.u(2)?;
                reader.u(1)?;
                reader.u(5)?;
                reader.u(32)?;
                reader.u(1)?;
                reader.u(1)?;
                reader.u(1)?;
                reader.u(1)?;
                reader.u(43)?;
                reader.u(1)?;
            }
            if level[index] == 1 {
                reader.u(8)?;
            }
        }
    }
    reader.ue()?;
    if reader.ue()? == 3 {
        reader.u(1)?;
    }
    let width = reader.ue()?;
    let height = reader.ue()?;
    Some((width, height))
}

/// 从 Annex-B 数据里找 SPS。返回 (宽, 高, 是否 HEVC) 。
fn scan_sps(data: &[u8]) -> Option<(u32, u32)> {
    let mut index = 0usize;
    while index + 4 < data.len() {
        if data[index] != 0 || data[index + 1] != 0 || data[index + 2] != 1 {
            index += 1;
            continue;
        }
        let nal = data[index + 3];
        let header_len = if (nal & 0x80) == 0 {
            // H.264：nal_unit_type = nal & 0x1F
            if nal & 0x1F == 7 {
                1
            } else {
                index += 3;
                continue;
            }
        } else {
            // HEVC：nal_unit_type = (nal >> 1) & 0x3F
            if (nal >> 1) & 0x3F == 33 {
                2
            } else {
                index += 3;
                continue;
            }
        };
        let start = index + 3 + header_len;
        let mut end = data.len();
        let mut cursor = start;
        while cursor + 2 < data.len() {
            if data[cursor] == 0 && data[cursor + 1] == 0 && data[cursor + 2] == 1 {
                end = cursor;
                break;
            }
            cursor += 1;
        }
        // 去仿真预防字节
        let mut rbsp = Vec::with_capacity(end - start);
        let mut cursor = start;
        while cursor < end {
            if cursor + 2 < end && data[cursor] == 0 && data[cursor + 1] == 0 && data[cursor + 2] == 3
            {
                rbsp.push(0);
                rbsp.push(0);
                cursor += 3;
            } else {
                rbsp.push(data[cursor]);
                cursor += 1;
            }
        }
        let size = if header_len == 1 {
            parse_h264_sps(&rbsp)
        } else {
            parse_hevc_sps(&rbsp)
        };
        if let Some((w, h)) = accept(size) {
            return Some((w, h));
        }
        index = end;
    }
    None
}

fn ts_size(file: &mut File, filesize: u64) -> Option<(u32, u32)> {
    let limit = filesize.min(TS_MAX_READ) as usize;
    let mut data = vec![0u8; limit];
    if file.seek(SeekFrom::Start(0)).is_err() || file.read_exact(&mut data).is_err() {
        return None;
    }
    // 直接扫整段（188 字节包边界对 Annex-B 扫描没有影响）。
    scan_sps(&data)
}

// ---------------------------------------------------------------------------
// MPEG-PS（sequence header）
// ---------------------------------------------------------------------------

fn ps_size(file: &mut File, filesize: u64) -> Option<(u32, u32)> {
    let limit = filesize.min(PS_PREFIX) as usize;
    let mut data = vec![0u8; limit];
    if file.seek(SeekFrom::Start(0)).is_err() || file.read_exact(&mut data).is_err() {
        return None;
    }
    let mut index = 0usize;
    while index + 12 < data.len() {
        if data[index] == 0 && data[index + 1] == 0 && data[index + 2] == 1 && data[index + 3] == 0xB3 {
            let width = ((data[index + 4] as u32) << 4) | ((data[index + 5] as u32) >> 4);
            let height = (((data[index + 5] & 0x0F) as u32) << 8) | data[index + 6] as u32;
            if width > 0 && height > 0 {
                return Some((width, height));
            }
        }
        index += 1;
    }
    scan_sps(&data)
}

// ---------------------------------------------------------------------------
// 总入口
// ---------------------------------------------------------------------------

pub fn probe_size(path: &Path) -> Option<(u32, u32)> {
    let filesize = fs::metadata(path).ok()?.len();
    if filesize == 0 {
        return None;
    }
    let ext = ext_lower(path);
    let mut file = File::open(path).ok()?;
    let mut head = [0u8; 200];
    let read = file.read(&mut head).unwrap_or(0);
    if read < 12 {
        return None;
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    let size = if MP4_EXTS.contains(&ext.as_str()) {
        mp4_size(&mut file, filesize)
    } else if MKV_EXTS.contains(&ext.as_str()) {
        let limit = filesize.min(MKV_PREFIX) as usize;
        let mut buffer = vec![0u8; limit];
        file.read_exact(&mut buffer).ok()?;
        mkv_size(&buffer)
    } else if AVI_EXTS.contains(&ext.as_str()) {
        avi_size(&mut file, filesize)
    } else if ASF_EXTS.contains(&ext.as_str()) {
        asf_size(&mut file, filesize)
    } else if FLV_EXTS.contains(&ext.as_str()) {
        flv_size(&mut file, filesize)
    } else if TS_EXTS.contains(&ext.as_str()) {
        ts_size(&mut file, filesize)
    } else if PS_EXTS.contains(&ext.as_str()) {
        ps_size(&mut file, filesize)
    } else if &head[4..8] == b"ftyp" || &head[4..8] == b"moov" {
        mp4_size(&mut file, filesize)
    } else if &head[0..4] == b"RIFF" && &head[8..12] == b"AVI " {
        avi_size(&mut file, filesize)
    } else if &head[0..3] == b"FLV" {
        flv_size(&mut file, filesize)
    } else if &head[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        let limit = filesize.min(MKV_PREFIX) as usize;
        let mut buffer = vec![0u8; limit];
        file.read_exact(&mut buffer).ok()?;
        mkv_size(&buffer)
    } else if read > 16 && head[0..16] == ASF_HEADER {
        asf_size(&mut file, filesize)
    } else if read > 188 && head[0] == 0x47 && head[188] == 0x47 {
        ts_size(&mut file, filesize)
    } else {
        ps_size(&mut file, filesize)
    };
    accept(size)
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub horizontal: usize,
    pub vertical: usize,
    pub unknown: usize,
    pub failed: usize,
}

fn normalize_exts(text: &str) -> HashSet<String> {
    text.replace(['，', '、', '；', ',', ';'], " ")
        .split_whitespace()
        .map(|item| {
            let item = item.trim_start_matches('*');
            let item = item.trim_start_matches('.');
            item.to_lowercase()
        })
        .filter(|item| !item.is_empty())
        .collect()
}

fn unique_path(path: &Path) -> PathBuf {
    if !fsops::path_exists(&path) {
        return path.to_path_buf();
    }
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let parent = path.parent().unwrap_or(Path::new("."));
    for index in 1..10_000 {
        let name = if ext.is_empty() {
            format!("{stem}_{index}")
        } else {
            format!("{stem}_{index}.{ext}")
        };
        let candidate = parent.join(name);
        if !fsops::path_exists(&candidate) {
            return candidate;
        }
    }
    path.to_path_buf()
}

fn move_one(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::copy(src, dst)?;
            fs::remove_file(src)
        }
    }
}

/// ⑩ 主流程：只处理当前层，按横竖屏移入「横屏」「竖屏」，识别不出的可选移入「未识别」。
pub fn run(
    source: &Path,
    exts_text: &str,
    move_unknown: bool,
    log: &mut impl FnMut(String, u8),
) -> Result<Summary, String> {
    if !source.is_dir() {
        return Err(format!("目录不存在或不是文件夹：{}", source.display()));
    }
    let exts = normalize_exts(exts_text);
    if exts.is_empty() {
        return Err("视频格式为空，请至少填写一种。".into());
    }
    let mut files: Vec<PathBuf> = fs::read_dir(source)
        .map_err(|error| format!("读取目录失败：{error}"))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && exts.contains(&ext_lower(path)))
        .collect();
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    if files.is_empty() {
        let mut list: Vec<String> = exts.iter().cloned().collect();
        list.sort();
        log(
            format!("未找到视频文件（格式：{}）", list.join(" ")),
            0,
        );
        return Ok(Summary::default());
    }

    log(format!("找到 {} 个视频文件，开始识别…", files.len()), 0);
    let mut summary = Summary::default();
    for path in files {
        let name = path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        match probe_size(&path) {
            Some((w, h)) if w > h => {
                summary.horizontal += 1;
                log(format!("[横屏 {w}×{h}] {name}"), 0);
                let dir = source.join("横屏");
                if let Err(error) = fs::create_dir_all(&dir) {
                    summary.failed += 1;
                    log(format!("  创建目录失败：{error}"), 2);
                    continue;
                }
                if let Err(error) = move_one(&path, &unique_path(&dir.join(&name))) {
                    summary.failed += 1;
                    log(format!("  移动失败：{error}"), 2);
                }
            }
            Some((w, h)) if h > w => {
                summary.vertical += 1;
                log(format!("[竖屏 {w}×{h}] {name}"), 0);
                let dir = source.join("竖屏");
                if let Err(error) = fs::create_dir_all(&dir) {
                    summary.failed += 1;
                    log(format!("  创建目录失败：{error}"), 2);
                    continue;
                }
                if let Err(error) = move_one(&path, &unique_path(&dir.join(&name))) {
                    summary.failed += 1;
                    log(format!("  移动失败：{error}"), 2);
                }
            }
            _ => {
                summary.unknown += 1;
                log(format!("[未识别] {name}"), 2);
                if move_unknown {
                    let dir = source.join("未识别");
                    if let Err(error) = fs::create_dir_all(&dir) {
                        summary.failed += 1;
                        log(format!("  创建目录失败：{error}"), 2);
                        continue;
                    }
                    if let Err(error) = move_one(&path, &unique_path(&dir.join(&name))) {
                        summary.failed += 1;
                        log(format!("  移动失败：{error}"), 2);
                    }
                }
            }
        }
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ft-orient-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 最小 MP4：moov/trak/mdia/hdlr(vide)/tkhd，只够读宽高。
    fn write_mp4(path: &Path, width: u32, height: u32) {
        fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        }
        let mut hdlr = vec![0u8; 8];
        hdlr.extend_from_slice(b"vide");
        let hdlr = bx(b"hdlr", &hdlr);

        let mut tkhd = vec![0u8; 84];
        tkhd[0] = 0; // version 0
        tkhd[84 - 8..84 - 4].copy_from_slice(&(width << 16).to_be_bytes());
        tkhd[84 - 4..84].copy_from_slice(&(height << 16).to_be_bytes());
        let tkhd = bx(b"tkhd", &tkhd);

        let mut mdia_body = Vec::new();
        mdia_body.extend_from_slice(&hdlr);
        let mdia = bx(b"mdia", &mdia_body);
        let mut trak_body = Vec::new();
        trak_body.extend_from_slice(&tkhd);
        trak_body.extend_from_slice(&mdia);
        let trak = bx(b"trak", &trak_body);
        let moov = bx(b"moov", &trak);
        let ftyp = bx(b"ftyp", b"isom\0\0\0\0isommp41");
        let mut data = Vec::new();
        data.extend_from_slice(&ftyp);
        data.extend_from_slice(&moov);
        let mut file = fs::File::create(path).unwrap();
        file.write_all(&data).unwrap();
    }

    #[test]
    fn reads_mp4_dimensions() {
        let dir = temp_dir("mp4");
        let path = dir.join("a.mp4");
        write_mp4(&path, 1920, 1080);
        assert_eq!(probe_size(&path), Some((1920, 1080)));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn classifies_and_moves() {
        let dir = temp_dir("move");
        write_mp4(&dir.join("h.mp4"), 1920, 1080);
        write_mp4(&dir.join("v.mp4"), 1080, 1920);
        fs::write(dir.join("skip.txt"), b"x").unwrap();
        let mut lines = Vec::new();
        let summary = run(&dir, "mp4", false, &mut |message, _| lines.push(message)).unwrap();
        assert_eq!(summary.horizontal, 1);
        assert_eq!(summary.vertical, 1);
        assert!(dir.join("横屏").join("h.mp4").is_file());
        assert!(dir.join("竖屏").join("v.mp4").is_file());
        assert!(dir.join("skip.txt").is_file());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_empty_ext_list() {
        let dir = temp_dir("empty");
        assert!(run(&dir, "  ", false, &mut |_, _| {}).is_err());
        let _ = fs::remove_dir_all(dir);
    }
}
