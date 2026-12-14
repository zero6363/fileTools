//! ㉑ 哈希扫描：文件哈希库的建档 / 预检 / 校验。
//!
//! 库结构与 Python 版完全一致（`filehash.db`）：
//! - `file_records(id, rel_path NOCASE UNIQUE, sha256, file_size, mtime,
//!    last_hash_time, status, note)`；
//! - `scan_history(...)` 记录每次操作。
//!
//! 五种模式（与 Python 同名同义）：
//! - `quick`    快速建档：改库，不算哈希（size+mtime 判断）；
//! - `precheck` 快速预检：只读，不算哈希；
//! - `full`     完整建档：改库，算 SHA-256；
//! - `verify`   完整检查：只读，算 SHA-256；
//! - `sample`   库内抽查：只读，从库里按体积均匀抽样重算。

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::TimeZone;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::fsops;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS file_records (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    rel_path TEXT NOT NULL COLLATE NOCASE,
    sha256 TEXT,
    file_size INTEGER,
    mtime REAL,
    last_hash_time REAL,
    status TEXT DEFAULT 'active',
    note TEXT,
    UNIQUE(rel_path)
);
CREATE INDEX IF NOT EXISTS idx_sha256 ON file_records(sha256);
CREATE INDEX IF NOT EXISTS idx_status ON file_records(status);

CREATE TABLE IF NOT EXISTS scan_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    started_at REAL,
    finished_at REAL NOT NULL,
    op TEXT NOT NULL,
    status TEXT NOT NULL,
    total INTEGER DEFAULT 0,
    processed INTEGER DEFAULT 0,
    added INTEGER DEFAULT 0,
    updated INTEGER DEFAULT 0,
    removed INTEGER DEFAULT 0,
    failed INTEGER DEFAULT 0,
    detail TEXT
);
CREATE INDEX IF NOT EXISTS idx_scan_history_time
    ON scan_history(finished_at DESC);
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Quick,
    Precheck,
    Full,
    Verify,
    Sample,
}

impl Mode {
    pub fn from_index(index: i64) -> Self {
        match index {
            0 => Mode::Quick,
            1 => Mode::Precheck,
            2 => Mode::Full,
            3 => Mode::Verify,
            _ => Mode::Sample,
        }
    }

    fn writable(self) -> bool {
        matches!(self, Mode::Quick | Mode::Full)
    }

    fn hashing(self) -> bool {
        matches!(self, Mode::Full | Mode::Verify | Mode::Sample)
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Quick => "快速建档·改库",
            Mode::Precheck => "快速预检·只读",
            Mode::Full => "完整建档·改库校验",
            Mode::Verify => "完整检查·只读校验",
            Mode::Sample => "库内抽查·只读",
        }
    }

    fn history_op(self) -> &'static str {
        match self {
            Mode::Quick | Mode::Full => "scan",
            _ => "verify",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub source: PathBuf,
    /// 库路径；空 = 源目录/filehash.db
    pub db: PathBuf,
    pub mode: Mode,
    pub recursive: bool,
    /// 随机抽查体积百分比（sample 模式，1–100）
    pub sample_percent: usize,
    /// 低速模式：每读一块主动让出一点时间，避免占满正在使用的磁盘。
    pub slow: bool,
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub files: usize,
    pub new: usize,
    pub changed: usize,
    pub missing: usize,
    pub restored: usize,
    pub filled: usize,
    pub same: usize,
    pub hashed: usize,
    pub errors: usize,
    /// 用户中途点了「停止」：结果只包含停止前已处理的部分。
    pub cancelled: bool,
    /// 实际处理过的文件数；停止时用它说明“已扫描多少”，不是目录总数。
    pub processed: usize,
    /// 本次扫描产生差异的行，直接供底部结果表使用。
    pub rows: Vec<DiffRow>,
}

/// 扫描线程的停止请求。同一时间只允许一个扫描任务，因此用进程级开关即可。
static CANCEL: AtomicBool = AtomicBool::new(false);

pub fn request_cancel() {
    CANCEL.store(true, Ordering::SeqCst);
}

pub fn clear_cancel() {
    CANCEL.store(false, Ordering::SeqCst);
}

fn cancelled() -> bool {
    CANCEL.load(Ordering::SeqCst)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    Same,
    New,
    Changed,
    Missing,
    Restored,
    Filled,
}

impl DiffKind {
    pub fn code(self) -> i32 {
        match self {
            DiffKind::Same => 0,
            DiffKind::New => 1,
            DiffKind::Changed => 2,
            DiffKind::Missing => 3,
            DiffKind::Restored => 4,
            DiffKind::Filled => 5,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DiffKind::Same => "有效",
            DiffKind::New => "新增",
            DiffKind::Changed => "变更",
            DiffKind::Missing => "缺失",
            DiffKind::Restored => "新增",
            DiffKind::Filled => "补哈希",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiffRow {
    pub kind: DiffKind,
    pub rel_path: String,
    /// 跨库检索时记录所属扫描根目录；单库为空。
    pub root: String,
    pub size: Option<u64>,
    pub mtime: Option<f64>,
    pub last_hash_time: Option<f64>,
    pub sha256: Option<String>,
    pub note: String,
}

#[derive(Debug, Default, Clone)]
pub struct DbInfo {
    pub records: usize,
    pub active: usize,
    pub hashed: usize,
    /// 有效记录里还没有 SHA-256 的条数。
    pub unhashed: usize,
    pub missing: usize,
    pub total_bytes: u64,
    pub last_scan: f64,
}

#[derive(Debug, Default, Clone)]
pub struct MissingHashStats {
    pub count: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct DupGroup {
    pub sha256: String,
    pub size: Option<u64>,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorKind {
    Different,
    UpdateLeft,
    UpdateRight,
    OnlyLeft,
    OnlyRight,
    Same,
    /// 同名同修改时间，但大小或哈希不一致，无法判断哪边更新。
    Ambiguous,
}

impl MirrorKind {
    pub fn code(self) -> i32 {
        match self {
            MirrorKind::Different => 0,
            MirrorKind::UpdateLeft => 1,
            MirrorKind::UpdateRight => 2,
            MirrorKind::OnlyLeft => 3,
            MirrorKind::OnlyRight => 4,
            MirrorKind::Same => 5,
            MirrorKind::Ambiguous => 7,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            MirrorKind::Different => "内容不同",
            MirrorKind::UpdateLeft => "左侧有更新",
            MirrorKind::UpdateRight => "右侧有更新",
            MirrorKind::OnlyLeft => "只在左边",
            MirrorKind::OnlyRight => "只在右边",
            MirrorKind::Same => "内容一致",
            MirrorKind::Ambiguous => "无法比较",
        }
    }
}

#[derive(Debug, Clone)]
pub struct MirrorRow {
    pub kind: MirrorKind,
    pub left_rel: String,
    pub right_rel: String,
    pub left_sha: String,
    pub right_sha: String,
    pub left_size: Option<u64>,
    pub right_size: Option<u64>,
    pub left_mtime: Option<f64>,
    pub right_mtime: Option<f64>,
}

#[derive(Debug, Default, Clone)]
pub struct MirrorSummary {
    pub left_only: usize,
    pub right_only: usize,
    pub same: usize,
    pub different: usize,
    pub update_left: usize,
    pub update_right: usize,
    pub ambiguous: usize,
    pub renamed: usize,
    pub no_hash_left: usize,
    pub no_hash_right: usize,
    pub left_records: usize,
    pub right_records: usize,
    pub rows: Vec<MirrorRow>,
}

/// 读取库信息；库不存在时返回全 0，不报错，方便页面初始状态。
pub fn db_info(db_path: &Path) -> DbInfo {
    let Ok(conn) = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return DbInfo::default();
    };
    let mut info = DbInfo::default();
    let _ = conn.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN status IS NULL OR status='active' THEN 1 ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN sha256 IS NOT NULL AND sha256<>'' THEN 1 ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN (sha256 IS NULL OR sha256='') AND (status IS NULL OR status='active') THEN 1 ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN status='deleted' THEN 1 ELSE 0 END),0),
                COALESCE(SUM(file_size),0)
         FROM file_records",
        [],
        |row| {
            info.records = row.get::<_, i64>(0)? as usize;
            info.active = row.get::<_, i64>(1)? as usize;
            info.hashed = row.get::<_, i64>(2)? as usize;
            info.unhashed = row.get::<_, i64>(3)? as usize;
            info.missing = row.get::<_, i64>(4)? as usize;
            info.total_bytes = row.get::<_, i64>(5)?.max(0) as u64;
            Ok(())
        },
    );
    info.last_scan = db_scan_time(&conn);
    info
}

/// 统计有效记录中还没有 SHA256 的条数与库内记录体积。
pub fn missing_hash_stats(db_path: &Path) -> Result<MissingHashStats, String> {
    if !db_path.is_file() {
        return Err(format!("库不存在：{}", db_path.display()));
    }
    let conn = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| format!("打开数据库失败：{error}"))?;
    let mut stats = MissingHashStats::default();
    conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(file_size),0) FROM file_records
         WHERE (sha256 IS NULL OR sha256='')
           AND (status IS NULL OR status='active')",
        [],
        |row| {
            stats.count = row.get::<_, i64>(0)?.max(0) as usize;
            stats.bytes = row.get::<_, i64>(1)?.max(0) as u64;
            Ok(())
        },
    )
    .map_err(|error| format!("统计缺失哈希失败：{error}"))?;
    Ok(stats)
}

/// 目标库里是否存在指定目录前缀的记录（`prefix` 使用 `/` 分隔）。
fn like_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 4);
    for ch in value.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub fn db_has_prefix(db_path: &Path, prefix: &str) -> Result<bool, String> {
    if !db_path.is_file() {
        return Err(format!("库不存在：{}", db_path.display()));
    }
    let conn = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| format!("打开数据库失败：{error}"))?;
    let had_separator = prefix.ends_with('/') || prefix.ends_with('\\');
    let prefix = prefix.trim_matches(&['/', '\\'][..]).replace('\\', "/");
    if prefix.is_empty() {
        return Ok(true);
    }
    // 不能写 substr(replace(lower(rel_path),...))：那会让 SQLite 全表扫描。
    // rel_path 有 NOCASE 唯一索引，直接用 LIKE 前缀查询可以走索引。
    // 带结尾分隔符时只匹配该目录下的记录；不带时才允许精确匹配同名文件。
    let backslash = prefix.replace('/', "\\");
    for (base, separator) in [(backslash, '\\'), (prefix, '/')] {
        let exact = like_escape(&base);
        let child = format!("{}%", like_escape(&format!("{base}{separator}")));
        let patterns = if had_separator {
            vec![child]
        } else {
            vec![exact, child]
        };
        for pattern in patterns {
            let found: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM file_records
                     WHERE rel_path LIKE ?1 ESCAPE '\\'
                     LIMIT 1",
                    params![pattern],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| format!("查询上级库失败：{error}"))?;
            if found.is_some() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// 扫描记录：存在各扫描根目录的 filehash.db 的 scan_history 表里。
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub id: i64,
    pub started_at: f64,
    pub finished_at: f64,
    pub op: String,
    pub status: String,
    pub total: i64,
    pub processed: i64,
    pub added: i64,
    pub updated: i64,
    pub removed: i64,
    pub failed: i64,
    pub detail: String,
}

/// 读扫描记录（新→旧）。老库没有 scan_history 表时返回空列表，不报错。
pub fn read_history(db_path: &Path, limit: usize) -> Result<Vec<HistoryEntry>, String> {
    if !db_path.is_file() {
        return Ok(Vec::new());
    }
    let connection = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| format!("打开数据库失败：{error}"))?;
    let mut statement = match connection.prepare(
        "SELECT id, started_at, finished_at, op, status, total, processed,
                added, updated, removed, failed, detail
         FROM scan_history ORDER BY finished_at DESC, id DESC LIMIT ?1",
    ) {
        Ok(statement) => statement,
        // 兼容没有 scan_history 表的老库
        Err(_) => return Ok(Vec::new()),
    };
    let rows = statement
        .query_map(params![limit.max(1) as i64], |row| {
            Ok(HistoryEntry {
                id: row.get(0)?,
                started_at: row.get(1)?,
                finished_at: row.get(2)?,
                op: row.get::<_, String>(3)?,
                status: row.get::<_, String>(4)?,
                total: row.get(5)?,
                processed: row.get(6)?,
                added: row.get(7)?,
                updated: row.get(8)?,
                removed: row.get(9)?,
                failed: row.get(10)?,
                detail: row.get::<_, Option<String>>(11)?.unwrap_or_default(),
            })
        })
        .map_err(|error| format!("读取扫描记录失败：{error}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|error| format!("读取扫描记录失败：{error}"))?);
    }
    Ok(out)
}

/// 补记一条扫描记录（失败 / 中断等没有走到正常收尾的路径）。
pub fn append_history(
    db_path: &Path,
    op: &str,
    status: &str,
    total: i64,
    processed: i64,
    added: i64,
    updated: i64,
    removed: i64,
    failed: i64,
    detail: &str,
) -> Result<(), String> {
    if !db_path.is_file() {
        return Ok(());
    }
    let connection = Connection::open(db_path).map_err(|error| format!("打开数据库失败：{error}"))?;
    let _ = connection.execute_batch(SCHEMA);
    let now = now_secs();
    connection
        .execute(
            "INSERT INTO scan_history(started_at, finished_at, op, status, total, processed,
             added, updated, removed, failed, detail) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
            params![now, now, op, status, total, processed, added, updated, removed, failed, detail],
        )
        .map_err(|error| format!("写扫描历史失败：{error}"))?;
    Ok(())
}

/// 读取整库记录，供“查看当前库”和初始列表使用。
pub fn load_records(db_path: &Path) -> Result<Vec<DiffRow>, String> {
    if !db_path.is_file() {
        return Err(format!("库不存在：{}", db_path.display()));
    }
    let conn = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| format!("打开库失败：{error}"))?;
    let mut stmt = conn
        .prepare(
            "SELECT rel_path, sha256, file_size, mtime, last_hash_time, status
             FROM file_records ORDER BY rel_path COLLATE NOCASE",
        )
        .map_err(|error| format!("查询失败：{error}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(DiffRow {
                root: String::new(), kind: DiffKind::Same,
                rel_path: row.get(0)?,
                sha256: row.get(1)?,
                size: row.get::<_, Option<i64>>(2)?.map(|value| value.max(0) as u64),
                mtime: row.get(3)?,
                last_hash_time: row.get(4)?,
                note: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            })
        })
        .map_err(|error| format!("读取失败：{error}"))?;
    Ok(rows
        .flatten()
        .map(|mut row| {
            if row.note.eq_ignore_ascii_case("deleted") {
                row.kind = DiffKind::Missing;
                row.note = "库里标记为缺失".into();
            } else {
                row.note = "库里记录".into();
            }
            row
        })
        .collect())
}

/// 「所有管理目录」搜索：在单个库里按路径或 SHA256 前缀检索。
/// SQL 先过滤，避免跨库时把整库记录全部搬进内存。
pub fn search_records(
    db_path: &Path,
    keyword: &str,
    by_sha: bool,
    include_missing: bool,
) -> Result<Vec<DiffRow>, String> {
    if !db_path.is_file() {
        return Err(format!("库不存在：{}", db_path.display()));
    }
    let keyword = keyword.trim().to_lowercase();
    let conn = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| format!("打开库失败：{error}"))?;
    let mut sql = String::from(
        "SELECT rel_path, sha256, file_size, mtime, last_hash_time, status
         FROM file_records WHERE 1=1",
    );
    if !include_missing {
        sql.push_str(" AND status <> 'deleted'");
    }
    if !keyword.is_empty() {
        if by_sha {
            sql.push_str(" AND lower(ifnull(sha256, '')) LIKE ?1 || '%'");
        } else {
            sql.push_str(" AND lower(rel_path) LIKE '%' || ?1 || '%'");
        }
    }
    sql.push_str(" ORDER BY rel_path COLLATE NOCASE");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|error| format!("查询失败：{error}"))?;
    let mapper = |row: &rusqlite::Row<'_>| -> rusqlite::Result<DiffRow> {
        Ok(DiffRow {
            root: String::new(), kind: DiffKind::Same,
            rel_path: row.get(0)?,
            sha256: row.get(1)?,
            size: row.get::<_, Option<i64>>(2)?.map(|value| value.max(0) as u64),
            mtime: row.get(3)?,
            last_hash_time: row.get(4)?,
            note: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
        })
    };
    let mapped = if keyword.is_empty() {
        stmt.query_map([], mapper)
    } else {
        stmt.query_map(params![keyword], mapper)
    }
    .map_err(|error| format!("读取失败：{error}"))?;
    Ok(mapped
        .flatten()
        .map(|mut row| {
            if row.note.eq_ignore_ascii_case("deleted") {
                row.kind = DiffKind::Missing;
                row.note = "库里标记为缺失".into();
            } else {
                row.note = "库里记录".into();
            }
            row
        })
        .collect())
}

/// 「查看结果」里按选中的相对路径重新算哈希。只返回有差异的行；
/// 一致的记录不返回，文件不存在的返回 Missing，库内标记 deleted 但文件仍在的返回 Restored。
#[derive(Debug, Default, Clone)]
pub struct SelectedCheck {
    pub rows: Vec<DiffRow>,
    pub checked: usize,
    pub cancelled: bool,
}

pub fn check_selected(
    db_path: &Path,
    root: &Path,
    rels: &[String],
    log: &mut impl FnMut(String, u8),
    progress: &mut impl FnMut(usize, usize),
) -> Result<SelectedCheck, String> {
    let records: HashMap<String, DiffRow> = load_records(db_path)?
        .into_iter()
        .map(|row| (row.rel_path.to_lowercase(), row))
        .collect();
    let total = rels.len();
    let mut outcome = SelectedCheck::default();
    for (position, rel) in rels.iter().enumerate() {
        if cancelled() {
            outcome.cancelled = true;
            break;
        }
        progress(position, total);
        let Some(record) = records.get(&rel.to_lowercase()) else {
            log(format!("跳过（库内无记录）：{rel}"), 2);
            continue;
        };
        let absolute = root.join(rel.replace('\\', "/"));
        let metadata = match fs::metadata(&absolute) {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => {
                outcome.checked += 1;
                outcome.rows.push(DiffRow {
                    root: String::new(), kind: DiffKind::Missing,
                    rel_path: record.rel_path.clone(),
                    size: record.size,
                    mtime: record.mtime,
                    last_hash_time: record.last_hash_time,
                    sha256: None,
                    note: "文件不存在".into(),
                });
                log(format!("缺失  {}", record.rel_path), 2);
                continue;
            }
        };
        let digest = match sha256_file(&absolute) {
            Ok(digest) => digest,
            Err(error) => {
                log(format!("跳过（读取失败）：{}：{error}", record.rel_path), 2);
                continue;
            }
        };
        outcome.checked += 1;
        let new_size = metadata.len();
        let new_mtime = mtime_secs(&metadata);
        let stored = record.sha256.as_deref().unwrap_or("").trim();
        let missing_hash = stored.is_empty();
        let kind = if missing_hash {
            // 与完整扫描同一口径：缺哈希但大小变了 → 变更，不是补哈希。
            if missing_hash_size_changed(record.size, new_size) {
                DiffKind::Changed
            } else {
                DiffKind::Filled
            }
        } else if stored.eq_ignore_ascii_case(&digest) {
            if record.kind == DiffKind::Missing {
                DiffKind::Restored
            } else {
                DiffKind::Same
            }
        } else {
            DiffKind::Changed
        };
        if kind == DiffKind::Same {
            continue;
        }
        let detail = change_detail(record.size, Some(new_size), record.mtime, Some(new_mtime));
        let note = match kind {
            DiffKind::Changed if missing_hash => {
                if detail.is_empty() {
                    "库内缺哈希 · 大小已变，内容未验证".to_string()
                } else {
                    format!("库内缺哈希 · {detail}")
                }
            }
            DiffKind::Changed if detail.is_empty() => "内容变化".to_string(),
            DiffKind::Changed => detail,
            DiffKind::Filled => {
                if detail.is_empty() {
                    "库内缺哈希".to_string()
                } else {
                    // 大小没变、只是修改时间变了：内容同样无法验证。
                    format!("库内缺哈希 · {detail}")
                }
            }
            DiffKind::Restored => "库内标记缺失，文件仍在".to_string(),
            _ => "检查结果".to_string(),
        };
        outcome.rows.push(DiffRow {
            kind,
            root: String::new(),
            rel_path: record.rel_path.clone(),
            size: Some(new_size),
            mtime: Some(new_mtime),
            last_hash_time: Some(now_secs()),
            sha256: Some(digest),
            note,
        });
        log(
            format!("{}  {}", kind.label(), record.rel_path),
            if kind == DiffKind::Changed { 2 } else { 0 },
        );
    }
    if !outcome.cancelled {
        progress(total, total);
    }
    Ok(outcome)
}

/// 只补齐库里还没有 SHA256 的有效记录；不动已有哈希。
pub fn fill_missing(
    db_path: &Path,
    root: &Path,
    log: &mut impl FnMut(String, u8),
) -> Result<Summary, String> {
    fill_missing_with_progress(db_path, root, log, &mut |_, _| {}, false)
}

pub fn fill_missing_with_progress(
    db_path: &Path,
    root: &Path,
    log: &mut impl FnMut(String, u8),
    progress: &mut impl FnMut(usize, usize),
    slow: bool,
) -> Result<Summary, String> {
    let connection = open_db(db_path, true)?;
    probe_write(&connection)?;
    let mut stmt = connection
        .prepare(
            "SELECT id, rel_path, file_size FROM file_records
             WHERE (sha256 IS NULL OR sha256='') AND (status IS NULL OR status='active')
             ORDER BY rel_path COLLATE NOCASE",
        )
        .map_err(|error| format!("查询失败：{error}"))?;
    let pending: Vec<(i64, String, Option<i64>)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(|error| format!("读取失败：{error}"))?
        .flatten()
        .collect();
    drop(stmt);
    let mut summary = Summary {
        files: pending.len(),
        ..Default::default()
    };
    if pending.is_empty() {
        log("没有需要补齐哈希的记录。".into(), 1);
        return Ok(summary);
    }
    log(format!("需要补齐 {} 条记录…", pending.len()), 0);
    let total_pending = pending.len();
    progress(0, total_pending);
    for (index, (id, rel, size)) in pending.into_iter().enumerate() {
        if cancelled() {
            summary.cancelled = true;
            break;
        }
        progress(index + 1, total_pending);
        let absolute = root.join(rel.replace('\\', std::path::MAIN_SEPARATOR_STR));
        if !absolute.is_file() {
            summary.missing += 1;
            summary.errors += 1;
            log(format!("跳过（文件不存在）　{rel}"), 2);
            continue;
        }
        match sha256_file_paced(&absolute, slow) {
            Ok(digest) => {
                // 只补哈希与校验时间：文件大小 / 修改时间 / 状态一概不动。
                // 每条立即入库，中途停止也不丢已算完的结果。
                connection
                    .execute(
                        "UPDATE file_records SET sha256=?, last_hash_time=? WHERE id=?",
                        params![digest, now_secs(), id],
                    )
                    .map_err(|error| format!("写记录失败：{error}"))?;
                summary.filled += 1;
                summary.hashed += 1;
                summary.rows.push(DiffRow {
                    root: String::new(), kind: DiffKind::Filled,
                    rel_path: rel,
                    size: size.map(|value| value.max(0) as u64),
                    mtime: None,
                    last_hash_time: Some(now_secs()),
                    sha256: Some(digest),
                    note: "库内缺哈希".into(),
                });
            }
            Err(error) => {
                summary.errors += 1;
                log(format!("读取失败　{rel}：{error}"), 2);
            }
        }
    }
    summary.processed = summary.filled + summary.errors;
    let _ = append_history(
        db_path,
        "fill",
        if summary.cancelled {
            "cancelled"
        } else if summary.errors > 0 {
            "partial"
        } else {
            "done"
        },
        summary.files as i64,
        summary.filled as i64,
        0,
        summary.filled as i64,
        0,
        summary.errors as i64,
        if summary.cancelled {
            "补齐哈希（已停止）"
        } else {
            "补齐哈希"
        },
    );
    log(
        if summary.cancelled {
            format!(
                "补齐已停止：已处理 {} 条｜成功 {}｜缺失/失败 {}",
                summary.filled + summary.errors,
                summary.filled,
                summary.errors
            )
        } else {
            format!(
                "补齐完成：{} 条｜成功 {}｜缺失/失败 {}",
                summary.files, summary.filled, summary.errors
            )
        },
        1,
    );
    Ok(summary)
}

/// 库内按 SHA256 找重复文件；只返回至少两条记录的分组。
pub fn find_duplicates(db_path: &Path, limit_groups: usize) -> Result<Vec<DupGroup>, String> {
    if !db_path.is_file() {
        return Err(format!("库不存在：{}", db_path.display()));
    }
    let conn = Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| format!("打开库失败：{error}"))?;
    let mut stmt = conn
        .prepare(
            "SELECT sha256, file_size, COUNT(*) FROM file_records
             WHERE sha256 IS NOT NULL AND sha256<>'' AND (status IS NULL OR status='active')
             GROUP BY sha256 HAVING COUNT(*) > 1
             ORDER BY file_size DESC, sha256 LIMIT ?1",
        )
        .map_err(|error| format!("查询失败：{error}"))?;
    let groups = stmt
        .query_map(params![limit_groups.max(1) as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
            ))
        })
        .map_err(|error| format!("读取失败：{error}"))?
        .flatten()
        .collect::<Vec<_>>();
    let mut result = Vec::new();
    for (sha, size) in groups {
        let mut paths_stmt = conn
            .prepare(
                "SELECT rel_path FROM file_records
                 WHERE sha256=?1 AND (status IS NULL OR status='active')
                 ORDER BY rel_path LIMIT 20",
            )
            .map_err(|error| format!("查询失败：{error}"))?;
        let paths = paths_stmt
            .query_map(params![sha], |row| row.get::<_, String>(0))
            .map_err(|error| format!("读取失败：{error}"))?
            .flatten()
            .collect();
        result.push(DupGroup {
            sha256: sha,
            size: size.map(|value| value.max(0) as u64),
            paths,
        });
    }
    Ok(result)
}

/// 两个库按相对路径 + SHA256 做镜像比对，供“检查不重复”使用。
/// `include_same` 为 true 时把“内容一致”的行也放进 `rows`（界面需要筛选）。
pub fn compare_dbs(
    left_db: &Path,
    right_db: &Path,
    include_same: bool,
) -> Result<MirrorSummary, String> {
    let left = load_active_records(left_db)?;
    let right = load_active_records(right_db)?;
    let mut summary = MirrorSummary {
        left_records: left.len(),
        right_records: right.len(),
        ..Default::default()
    };
    let right_map: std::collections::HashMap<String, &DiffRow> = right
        .iter()
        .map(|row| (row.rel_path.to_lowercase(), row))
        .collect();
    let mut left_seen = std::collections::HashSet::new();
    for row in &left {
        let key = row.rel_path.to_lowercase();
        left_seen.insert(key.clone());
        match right_map.get(&key) {
            None => {
                summary.left_only += 1;
                summary.rows.push(MirrorRow {
                    kind: MirrorKind::OnlyLeft,
                    left_rel: row.rel_path.clone(),
                    right_rel: String::new(),
                    left_sha: row.sha256.clone().unwrap_or_default(),
                    right_sha: String::new(),
                    left_size: row.size,
                    right_size: None,
                    left_mtime: row.mtime,
                    right_mtime: None,
                });
            }
            Some(other) => {
                // 哈希相等时正常判为一致；但两边都有大小且大小矛盾时，说明库记录
                // 本身不一致，不能再当作可自动判断的“较新”，交给无法比较处理。
                let size_conflict = matches!((row.size, other.size), (Some(a), Some(b)) if a != b);
                let same = same_content(row, other) && !size_conflict;
                if same {
                    summary.same += 1;
                    if include_same {
                        summary.rows.push(mirror_row(MirrorKind::Same, row, other));
                    }
                    continue;
                }
                let kind = match (row.mtime, other.mtime) {
                    (Some(l), Some(r)) if (l - r).abs() <= 1e-6 => {
                        summary.ambiguous += 1;
                        MirrorKind::Ambiguous
                    }
                    (Some(l), Some(r)) if l > r + 1e-6 => {
                        summary.update_left += 1;
                        summary.different += 1;
                        MirrorKind::UpdateLeft
                    }
                    (Some(l), Some(r)) if r > l + 1e-6 => {
                        summary.update_right += 1;
                        summary.different += 1;
                        MirrorKind::UpdateRight
                    }
                    _ => {
                        summary.different += 1;
                        MirrorKind::Different
                    }
                };
                summary.rows.push(mirror_row(kind, row, other));
            }
        }
    }
    for row in &right {
        if left_seen.contains(&row.rel_path.to_lowercase()) {
            continue;
        }
        summary.right_only += 1;
        summary.rows.push(MirrorRow {
            kind: MirrorKind::OnlyRight,
            left_rel: String::new(),
            right_rel: row.rel_path.clone(),
            left_sha: String::new(),
            right_sha: row.sha256.clone().unwrap_or_default(),
            left_size: None,
            right_size: row.size,
            left_mtime: None,
            right_mtime: row.mtime,
        });
    }
    sort_mirror_rows(&mut summary.rows);
    Ok(summary)
}

/// 按 SHA256 对齐两个库，找出改名 / 移动（镜像的另一对应方式）。
pub fn compare_dbs_by_hash(left_db: &Path, right_db: &Path) -> Result<MirrorSummary, String> {
    let left = load_active_records(left_db)?;
    let right = load_active_records(right_db)?;
    let mut summary = MirrorSummary {
        left_records: left.len(),
        right_records: right.len(),
        ..Default::default()
    };
    let mut left_groups: std::collections::BTreeMap<String, Vec<&DiffRow>> =
        std::collections::BTreeMap::new();
    let mut right_groups: std::collections::BTreeMap<String, Vec<&DiffRow>> =
        std::collections::BTreeMap::new();
    for row in &left {
        match row.sha256.as_deref() {
            Some(sha) if !sha.is_empty() => left_groups.entry(sha.to_string()).or_default().push(row),
            _ => summary.no_hash_left += 1,
        }
    }
    for row in &right {
        match row.sha256.as_deref() {
            Some(sha) if !sha.is_empty() => right_groups.entry(sha.to_string()).or_default().push(row),
            _ => summary.no_hash_right += 1,
        }
    }
    for (sha, mut left_rows) in left_groups {
        left_rows.sort_by(|a, b| a.rel_path.to_lowercase().cmp(&b.rel_path.to_lowercase()));
        let mut right_rows = right_groups.remove(&sha).unwrap_or_default();
        right_rows.sort_by(|a, b| a.rel_path.to_lowercase().cmp(&b.rel_path.to_lowercase()));
        let paired = left_rows.len().min(right_rows.len());
        for index in 0..paired {
            let left_row = left_rows[index];
            let right_row = right_rows[index];
            summary.same += 1;
            if !left_row.rel_path.eq_ignore_ascii_case(&right_row.rel_path) {
                summary.renamed += 1;
            }
            let mut row = mirror_row(MirrorKind::Same, left_row, right_row);
            row.left_rel = left_row.rel_path.clone();
            row.right_rel = right_row.rel_path.clone();
            summary.rows.push(row);
        }
        for row in left_rows.iter().skip(paired) {
            summary.left_only += 1;
            summary.rows.push(MirrorRow {
                kind: MirrorKind::OnlyLeft,
                left_rel: row.rel_path.clone(),
                right_rel: String::new(),
                left_sha: row.sha256.clone().unwrap_or_default(),
                right_sha: String::new(),
                left_size: row.size,
                right_size: None,
                left_mtime: row.mtime,
                right_mtime: None,
            });
        }
        for row in right_rows.iter().skip(paired) {
            summary.right_only += 1;
            summary.rows.push(MirrorRow {
                kind: MirrorKind::OnlyRight,
                left_rel: String::new(),
                right_rel: row.rel_path.clone(),
                left_sha: String::new(),
                right_sha: row.sha256.clone().unwrap_or_default(),
                left_size: None,
                right_size: row.size,
                left_mtime: None,
                right_mtime: row.mtime,
            });
        }
    }
    for (_, right_rows) in right_groups {
        for row in right_rows {
            summary.right_only += 1;
            summary.rows.push(MirrorRow {
                kind: MirrorKind::OnlyRight,
                left_rel: String::new(),
                right_rel: row.rel_path.clone(),
                left_sha: String::new(),
                right_sha: row.sha256.clone().unwrap_or_default(),
                left_size: None,
                right_size: row.size,
                left_mtime: None,
                right_mtime: row.mtime,
            });
        }
    }
    sort_mirror_rows(&mut summary.rows);
    Ok(summary)
}

fn load_active_records(db_path: &Path) -> Result<Vec<DiffRow>, String> {
    Ok(load_records(db_path)?
        .into_iter()
        .filter(|row| row.kind != DiffKind::Missing)
        .collect())
}

#[derive(Debug, Default, Clone)]
pub struct WriteSummary {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub skipped: usize,
}

/// 镜像同步后回写目标库：大小 / 时间 / 哈希都以实际复制结果为准。
/// `sha256` 允许为空；为空时写 NULL，让之后的比对走大小 + 时间回退。
pub struct SyncedRecord {
    pub rel_path: String,
    pub sha256: String,
    pub size: Option<u64>,
    pub mtime: Option<f64>,
}

pub fn write_synced_records(db_path: &Path, records: &[SyncedRecord]) -> Result<(), String> {
    if records.is_empty() {
        return Ok(());
    }
    let mut conn = Connection::open(db_path).map_err(|error| format!("打开库失败：{error}"))?;
    conn.execute_batch(SCHEMA)
        .map_err(|error| format!("初始化库失败：{error}"))?;
    let now = now_secs();
    let transaction = conn
        .transaction()
        .map_err(|error| format!("开启事务失败：{error}"))?;
    for record in records {
        transaction
            .execute(
                "INSERT INTO file_records(rel_path, sha256, file_size, mtime, last_hash_time, status)
                 VALUES(?1, NULLIF(?2,''), ?3, ?4, ?5, 'active')
                 ON CONFLICT(rel_path) DO UPDATE SET
                    sha256=NULLIF(excluded.sha256,''),
                    file_size=excluded.file_size,
                    mtime=excluded.mtime,
                    last_hash_time=excluded.last_hash_time,
                    status='active'",
                params![
                    record.rel_path,
                    record.sha256,
                    record.size.map(|value| value as i64),
                    record.mtime,
                    now
                ],
            )
            .map_err(|error| format!("写入同步记录失败：{error}"))?;
    }
    transaction
        .execute(
            "INSERT INTO scan_history(started_at, finished_at, op, status, total, processed,
             added, updated, removed, failed) VALUES(?,?,?,?,?,?,?,?,?,0)",
            params![now, now_secs(), "mirror_sync", "done", records.len() as i64, records.len() as i64, 0, records.len() as i64, 0],
        )
        .map_err(|error| format!("写同步历史失败：{error}"))?;
    transaction
        .commit()
        .map_err(|error| format!("提交同步记录失败：{error}"))?;
    Ok(())
}

/// 把只读扫描（快速预检 / 完整检查 / 随机抽查）勾选的差异写回数据库。
pub fn write_selected(db_path: &Path, rows: &[DiffRow]) -> Result<WriteSummary, String> {
    write_selected_with_progress(db_path, rows, "", |_, _| {})
}

/// 写回差异，并实时回报已处理行数；`detail` 会写入扫描记录的明细列。
pub fn write_selected_with_progress(
    db_path: &Path,
    rows: &[DiffRow],
    detail: &str,
    mut progress: impl FnMut(usize, usize),
) -> Result<WriteSummary, String> {
    let mut conn = Connection::open(db_path).map_err(|error| format!("打开库失败：{error}"))?;
    conn.busy_timeout(Duration::from_secs(8))
        .map_err(|error| format!("设置数据库等待超时失败：{error}"))?;
    conn.execute_batch(SCHEMA)
        .map_err(|error| format!("初始化库失败：{error}"))?;
    let now = now_secs();
    let transaction = conn
        .transaction()
        .map_err(|error| format!("开启事务失败：{error}"))?;
    let mut summary = WriteSummary::default();
    progress(0, rows.len());
    for (index, row) in rows.iter().enumerate() {
        if row.kind == DiffKind::Same {
            summary.skipped += 1;
        } else if row.kind == DiffKind::Missing {
            let changed = transaction
                .execute(
                    "UPDATE file_records SET status='deleted' WHERE rel_path=?1 COLLATE NOCASE",
                    params![row.rel_path],
                )
                .map_err(|error| format!("标记缺失失败：{error}"))?;
            if changed > 0 {
                summary.removed += 1;
            } else {
                summary.skipped += 1;
            }
        } else {
            let exists: bool = transaction
                .query_row(
                    "SELECT 1 FROM file_records WHERE rel_path=?1 COLLATE NOCASE LIMIT 1",
                    params![row.rel_path],
                    |_| Ok(true),
                )
                .optional()
                .map_err(|error| format!("查询记录失败：{error}"))?
                .unwrap_or(false);
            transaction
                .execute(
                    "INSERT INTO file_records(rel_path, sha256, file_size, mtime, last_hash_time, status)
                     VALUES(?1, NULLIF(?2,''), ?3, ?4, ?5, 'active')
                     ON CONFLICT(rel_path) DO UPDATE SET
                        sha256=COALESCE(NULLIF(excluded.sha256,''), file_records.sha256),
                        file_size=COALESCE(excluded.file_size, file_records.file_size),
                        mtime=COALESCE(excluded.mtime, file_records.mtime),
                        last_hash_time=COALESCE(excluded.last_hash_time, file_records.last_hash_time),
                        status='active'",
                    params![
                        row.rel_path,
                        row.sha256.clone().unwrap_or_default(),
                        row.size.map(|value| value as i64),
                        row.mtime,
                        row.last_hash_time.or(Some(now))
                    ],
                )
                .map_err(|error| format!("写入记录失败：{error}"))?;
            if exists {
                summary.updated += 1;
            } else {
                summary.added += 1;
            }
        }
        if index % 128 == 0 || index + 1 == rows.len() {
            progress(index + 1, rows.len());
        }
    }
    let history_detail = if detail.is_empty() {
        format!(
            "新增 {}｜更新 {}｜标记缺失 {}｜跳过 {}",
            summary.added, summary.updated, summary.removed, summary.skipped
        )
    } else {
        format!(
            "{}：新增 {}｜更新 {}｜标记缺失 {}｜跳过 {}",
            detail, summary.added, summary.updated, summary.removed, summary.skipped
        )
    };
    transaction
        .execute(
            "INSERT INTO scan_history(started_at, finished_at, op, status, total, processed,
             added, updated, removed, failed, detail) VALUES(?,?,?,?,?,?,?,?,?,0,?)",
            params![
                now,
                now_secs(),
                "write_scan",
                "done",
                rows.len() as i64,
                (summary.added + summary.updated + summary.removed) as i64,
                summary.added as i64,
                summary.updated as i64,
                summary.removed as i64,
                history_detail
            ],
        )
        .map_err(|error| format!("写扫描历史失败：{error}"))?;
    transaction
        .commit()
        .map_err(|error| format!("提交失败：{error}"))?;
    Ok(summary)
}

fn same_content(left: &DiffRow, right: &DiffRow) -> bool {
    match (left.sha256.as_deref(), right.sha256.as_deref()) {
        (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => a.eq_ignore_ascii_case(b),
        _ => {
            left.size == right.size
                && left.mtime.is_some()
                && right.mtime.is_some()
                && (left.mtime.unwrap_or_default() - right.mtime.unwrap_or_default()).abs() <= 1e-6
        }
    }
}

fn mirror_row(kind: MirrorKind, left: &DiffRow, right: &DiffRow) -> MirrorRow {
    MirrorRow {
        kind,
        left_rel: left.rel_path.clone(),
        right_rel: right.rel_path.clone(),
        left_sha: left.sha256.clone().unwrap_or_default(),
        right_sha: right.sha256.clone().unwrap_or_default(),
        left_size: left.size,
        right_size: right.size,
        left_mtime: left.mtime,
        right_mtime: right.mtime,
    }
}

fn sort_mirror_rows(rows: &mut [MirrorRow]) {
    rows.sort_by(|a, b| {
        let ka = a.kind.code();
        let kb = b.kind.code();
        ka.cmp(&kb).then_with(|| {
            let left = if a.left_rel.is_empty() { &a.right_rel } else { &a.left_rel };
            let right = if b.left_rel.is_empty() { &b.right_rel } else { &b.left_rel };
            left.to_lowercase().cmp(&right.to_lowercase())
        })
    });
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs_f64())
        .unwrap_or(0.0)
}

/// 差异状态里的简短明细，例如「大小-700 MB · 时间+2小时」。
fn change_detail(
    old_size: Option<u64>,
    new_size: Option<u64>,
    old_mtime: Option<f64>,
    new_mtime: Option<f64>,
) -> String {
    let mut parts = Vec::new();
    if let (Some(old), Some(new)) = (old_size, new_size) {
        if old != new {
            let (sign, diff) = if new > old {
                ("+", new - old)
            } else {
                ("-", old - new)
            };
            parts.push(format!(
                "大小{sign}{}",
                sample_size_text(diff).replace(' ', "")
            ));
        }
    }
    if let (Some(old), Some(new)) = (old_mtime, new_mtime) {
        let diff = new - old;
        if diff.abs() >= 1.0 {
            let sign = if diff > 0.0 { "+" } else { "-" };
            parts.push(format!("时间{sign}{}", change_duration_text(diff.abs())));
        }
    }
    parts.join(" · ")
}

/// 库内缺哈希时的分类依据：大小确实变了 → 文件已不是库里记录的那一份，
/// 必须报「变更」；大小相同、或库内没有大小（旧库字段缺失）→ 只能归「补哈希」。
fn missing_hash_size_changed(old_size: Option<u64>, new_size: u64) -> bool {
    old_size.map(|old| old != new_size).unwrap_or(false)
}

fn change_duration_text(seconds: f64) -> String {
    let seconds = seconds.round().max(1.0) as u64;
    if seconds >= 86_400 {
        format!("{}天", seconds / 86_400)
    } else if seconds >= 3_600 {
        format!("{}小时", seconds / 3_600)
    } else if seconds >= 60 {
        format!("{}分钟", seconds / 60)
    } else {
        format!("{seconds}秒")
    }
}

fn mtime_secs(metadata: &fs::Metadata) -> f64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|value| value.as_secs_f64())
        .unwrap_or(0.0)
}

fn sha256_file(path: &Path) -> Result<String, String> {
    sha256_file_paced(path, false)
}

/// 计算 SHA-256；低速模式下每读完 1 MB 短暂让出磁盘，
/// 给正在使用该盘的程序留出读写窗口。代价是峰值吞吐下降。
fn sha256_file_paced(path: &Path, slow: bool) -> Result<String, String> {
    sha256_file_paced_inner(path, slow, false)?
        .ok_or_else(|| "读取已取消".to_string())
}

/// `check_cancel` 只给库内抽查用：一个几 GB 的单文件可能要读几十秒，
/// 外部点「停止」后至少要能在下一个 1 MB 块返回，而不是等整个文件读完。
/// 返回 `Ok(None)` 表示已取消，调用方不要把它记成读取失败。
fn sha256_file_paced_inner(
    path: &Path,
    slow: bool,
    check_cancel: bool,
) -> Result<Option<String>, String> {
    let file = File::open(path).map_err(|error| format!("{error}"))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        if check_cancel && cancelled() {
            return Ok(None);
        }
        let read = reader.read(&mut buffer).map_err(|error| format!("{error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        if slow {
            // 按实际读取字节数限速（约 50 MB/s）：给正在使用磁盘的程序留出足够窗口。
            let throttle_us = (read as u64).saturating_mul(20_000) / (1 << 20);
            if throttle_us > 0 {
                std::thread::sleep(Duration::from_micros(throttle_us));
            }
        }
    }
    Ok(Some(format!("{:x}", hasher.finalize())))
}

/// 与 Python 版保持一致：库里的 rel_path 统一用 `/` 分隔（见 tab_hashscan.py 文档）。
/// Windows 下 Path::join 同时接受 `/` 和 `\`，所以读取侧不需要额外转换。
fn rel_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// 遍历文件，返回 (rel, abs, size, mtime)。
fn walk(root: &Path, recursive: bool) -> Vec<(String, PathBuf, u64, f64)> {
    let mut result = walk_entries(root, recursive);
    // 自然排序键只算一次；原来的 sort_by(natural_cmp) 会在每次比较时
    // 重新 lower/chunks，10 万文件会退化成几十秒的纯 CPU 开销。
    result.sort_by_cached_key(|(rel, _, _, _)| fsops::natural_key(rel));
    result
}

/// Windows 下直接走 FindFirstFileW/FindNextFileW：目录枚举一次就把
/// 大小、mtime、属性都带回来，避免对 10 万个文件逐个 open/stat。
/// Python 的 os.scandir 快，靠的也是这套 API。
#[cfg(windows)]
fn walk_entries(root: &Path, recursive: bool) -> Vec<(String, PathBuf, u64, f64)> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct Win32FindDataW {
        attributes: u32,
        creation: FileTime,
        access: FileTime,
        write: FileTime,
        size_high: u32,
        size_low: u32,
        reserved0: u32,
        reserved1: u32,
        name: [u16; 260],
        alt_name: [u16; 14],
    }

    unsafe extern "system" {
        fn FindFirstFileW(pattern: *const u16, data: *mut Win32FindDataW) -> isize;
        fn FindNextFileW(handle: isize, data: *mut Win32FindDataW) -> i32;
        fn FindClose(handle: isize) -> i32;
    }

    struct FindGuard(isize);
    impl Drop for FindGuard {
        fn drop(&mut self) {
            unsafe {
                FindClose(self.0);
            }
        }
    }

    fn filetime_secs(value: FileTime) -> f64 {
        let ticks = ((value.high as u64) << 32) | value.low as u64;
        // 与 CPython 的 _PyTime_AsSecondsDouble 对齐：先拆成整秒 + 纳秒，
        // 再分别转 f64 相加。直接 (ticks-epoch)/1e7 会在部分值上差 1 ULP。
        let delta = ticks as i128 - 116_444_736_000_000_000i128;
        let secs = delta.div_euclid(10_000_000);
        let nanos = delta.rem_euclid(10_000_000) * 100;
        secs as f64 + nanos as f64 / 1_000_000_000.0
    }

    let mut result = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let pattern = dir.join("*");
        let wide: Vec<u16> = pattern
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut data = unsafe { std::mem::zeroed::<Win32FindDataW>() };
        let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
        if handle == INVALID_HANDLE_VALUE {
            continue;
        }
        let _guard = FindGuard(handle);
        loop {
            let name_len = data
                .name
                .iter()
                .position(|&value| value == 0)
                .unwrap_or(data.name.len());
            let name = OsString::from_wide(&data.name[..name_len]);
            let name_text = name.to_string_lossy();
            let skip = name_text == "."
                || name_text == ".."
                || name_text.eq_ignore_ascii_case("filehash.db-wal")
                || name_text.eq_ignore_ascii_case("filehash.db-shm")
                || data.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
            if !skip {
                let path = dir.join(&name);
                if data.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                    if recursive {
                        stack.push(path);
                    }
                } else {
                    let size = ((data.size_high as u64) << 32) | data.size_low as u64;
                    result.push((
                        rel_path(root, &path),
                        path,
                        size,
                        filetime_secs(data.write),
                    ));
                }
            }
            if unsafe { FindNextFileW(handle, &mut data) } == 0 {
                break;
            }
        }
    }
    result
}

#[cfg(not(windows))]
fn walk_entries(root: &Path, recursive: bool) -> Vec<(String, PathBuf, u64, f64)> {
    let mut result = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            // SQLite 的 WAL / SHM 边车文件不是用户数据，扫描与建档都忽略。
            if name == "filehash.db-wal" || name == "filehash.db-shm" {
                continue;
            }
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                if recursive {
                    stack.push(path);
                }
            } else if metadata.is_file() {
                result.push((
                    rel_path(root, &path),
                    path,
                    metadata.len(),
                    mtime_secs(&metadata),
                ));
            }
        }
    }
    result
}

/// 一行待处理文件：来自 TEMP todo 表，磁盘侧字段 + 库里旧记录字段。
struct TodoRow {
    rel: String,
    size: i64,
    mtime: f64,
    id: Option<i64>,
    sha256: Option<String>,
    old_size: Option<i64>,
    old_mtime: Option<f64>,
    status: Option<String>,
    last: Option<f64>,
}

fn open_db(path: &Path, writable: bool) -> Result<Connection, String> {
    let empty_readonly = !writable && !path.is_file();
    let connection = if writable {
        Connection::open(path)
    } else if empty_readonly {
        // 库还不存在时，只读扫描按“空库”比对：所有实际文件都显示为新增，
        // 但不创建 filehash.db，仍保持只读语义。
        Connection::open_in_memory()
    } else {
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    }
    .map_err(|error| format!("打开数据库失败：{error}"))?;
    if writable || empty_readonly {
        connection
            .execute_batch(SCHEMA)
            .map_err(|error| format!("初始化表失败：{error}"))?;
    }
    Ok(connection)
}

fn probe_write(connection: &Connection) -> Result<(), String> {
    connection
        .execute_batch("BEGIN IMMEDIATE; PRAGMA user_version; ROLLBACK;")
        .map_err(|error| {
            format!(
                "数据库不可写（只读/占用/磁盘满）：{error}\n请换一个有写权限的位置，或先关闭占用该库的其它程序。"
            )
        })
}

fn record_history(
    connection: &Connection,
    mode: Mode,
    summary: &Summary,
    status: &str,
) -> Result<(), String> {
    connection
        .execute(
            "INSERT INTO scan_history(started_at, finished_at, op, status, total, processed,
             added, updated, removed, failed) VALUES(?,?,?,?,?,?,?,?,?,?)",
            params![
                now_secs(),
                now_secs(),
                mode.history_op(),
                status,
                summary.files as i64,
                // 处理条数要含补哈希与恢复：以前漏这两类，历史里的
                // 「已处理」会小于实际扫描过的文件数。
                (summary.new + summary.changed + summary.same + summary.filled + summary.restored)
                    as i64,
                summary.new as i64,
                summary.changed as i64,
                summary.missing as i64,
                summary.errors as i64
            ],
        )
        .map_err(|error| format!("写扫描历史失败：{error}"))?;
    Ok(())
}

fn short_sha(value: &str) -> String {
    value.chars().take(12).collect()
}

// ---------------------------------------------------------------------------
// 导出 CSV / 合并库
// ---------------------------------------------------------------------------

pub fn fmt_time(seconds: Option<f64>) -> String {
    let Some(value) = seconds else {
        return String::new();
    };
    if value <= 0.0 {
        return String::new();
    }
    match chrono::Local.timestamp_opt(value as i64, 0) {
        chrono::LocalResult::Single(moment) => {
            moment.format("%Y-%m-%d %H:%M:%S").to_string()
        }
        _ => String::new(),
    }
}

fn csv_escape(value: &str) -> String {
    if value.contains(|ch| matches!(ch, ',' | '"' | '\n' | '\r')) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// 导出整库为 CSV（UTF-8 BOM，列与 Python 版一致）。
pub fn export_csv(db_path: &Path, root: Option<&Path>, out_path: &Path) -> Result<usize, String> {
    if !db_path.is_file() {
        return Err(format!("库不存在：{}", db_path.display()));
    }
    let conn = Connection::open(db_path).map_err(|error| format!("打开库失败：{error}"))?;
    let mut stmt = conn
        .prepare(
            "SELECT rel_path, sha256, file_size, mtime, last_hash_time, status
             FROM file_records ORDER BY rel_path",
        )
        .map_err(|error| format!("查询失败：{error}"))?;
    let mut text = String::from("\u{feff}");
    text.push_str(
        "相对路径,SHA256,哈希状态,文件大小(字节),修改时间,上次哈希校验,状态,分类,扫描根,绝对路径\r\n",
    );
    let root_text = root
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut count = 0usize;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<f64>>(3)?,
                row.get::<_, Option<f64>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })
        .map_err(|error| format!("查询失败：{error}"))?;
    for row in rows {
        let (rel, sha, size, mtime, last, status) = row.map_err(|error| error.to_string())?;
        let sha = sha.unwrap_or_default();
        let status = status.unwrap_or_else(|| "active".to_string());
        let is_diff = status != "active" && status != "deleted";
        let hash_state = if is_diff {
            "—".to_string()
        } else if sha.is_empty() {
            "未计算".to_string()
        } else {
            "已计算".to_string()
        };
        let status_text = match status.as_str() {
            "active" => "有效".to_string(),
            "deleted" => "缺失".to_string(),
            other => other.to_string(),
        };
        let category = if status == "deleted" { "缺失" } else { "" };
        let absolute = if root_text.is_empty() {
            String::new()
        } else {
            Path::new(&root_text).join(&rel).to_string_lossy().to_string()
        };
        text.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{}\r\n",
            csv_escape(&rel),
            csv_escape(&sha),
            csv_escape(&hash_state),
            size.map(|value| value.to_string()).unwrap_or_default(),
            fmt_time(mtime),
            fmt_time(last),
            csv_escape(&status_text),
            csv_escape(category),
            csv_escape(&root_text),
            csv_escape(&absolute)
        ));
        count += 1;
    }
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|error| format!("创建目录失败：{error}"))?;
        }
    }
    fs::write(out_path, text).map_err(|error| format!("写入 CSV 失败：{error}"))?;
    Ok(count)
}

/// 导出镜像比对结果（与对话框当前左右目录对应）。
pub fn export_mirror_csv(
    left_root: &Path,
    right_root: &Path,
    rows: &[MirrorRow],
    out_path: &Path,
) -> Result<usize, String> {
    let mut text = String::from("\u{feff}");
    text.push_str(
        "类别,左根目录,左相对路径,左SHA256,左大小(字节),左修改时间,右根目录,右相对路径,右SHA256,右大小(字节),右修改时间\r\n",
    );
    for row in rows {
        text.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{},{}\r\n",
            csv_escape(row.kind.label()),
            csv_escape(&left_root.to_string_lossy()),
            csv_escape(&row.left_rel),
            csv_escape(&row.left_sha),
            row.left_size.map(|value| value.to_string()).unwrap_or_default(),
            fmt_time(row.left_mtime),
            csv_escape(&right_root.to_string_lossy()),
            csv_escape(&row.right_rel),
            csv_escape(&row.right_sha),
            row.right_size.map(|value| value.to_string()).unwrap_or_default(),
            fmt_time(row.right_mtime)
        ));
    }
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|error| format!("创建目录失败：{error}"))?;
        }
    }
    fs::write(out_path, text).map_err(|error| format!("写入 CSV 失败：{error}"))?;
    Ok(rows.len())
}

fn db_scan_time(conn: &Connection) -> f64 {
    if let Ok(value) = conn.query_row(
        "SELECT MAX(finished_at) FROM scan_history",
        [],
        |row| row.get::<_, Option<f64>>(0),
    ) {
        if let Some(value) = value {
            if value > 0.0 {
                return value;
            }
        }
    }
    if let Ok(value) = conn.query_row(
        "SELECT MAX(last_hash_time) FROM file_records",
        [],
        |row| row.get::<_, Option<f64>>(0),
    ) {
        if let Some(value) = value {
            if value > 0.0 {
                return value;
            }
        }
    }
    0.0
}

fn rel_prefix(from: &Path, to: &Path) -> String {
    match to.strip_prefix(from) {
        Ok(rest) => rest
            .to_string_lossy()
            .replace('\\', "/")
            .trim_matches('/')
            .to_string(),
        Err(_) => String::new(),
    }
}

#[derive(Debug, Clone)]
pub struct MergePlan {
    pub target_root: PathBuf,
    pub target_db: PathBuf,
    pub sources: Vec<(String, PathBuf)>,
    /// 只接收来源库里位于该相对目录下的记录（`/` 分隔，空 = 全部）。
    /// 「用上级库」把上级库裁剪成目标目录这一支时使用。
    pub filter_prefix: String,
    /// 合并成功后是否删除来源库；向下合并为 true，用上级库为 false。
    pub delete_sources: bool,
    pub upward: bool,
}

#[derive(Debug, Default, Clone)]
pub struct MergeSummary {
    pub inserted: usize,
    pub updated: usize,
    pub skipped: usize,
    pub removed: usize,
}

/// 找子目录里的 filehash.db（浅 → 深）。
fn sub_dbs(root: &Path, own: &Path) -> Vec<(String, PathBuf)> {
    let mut result = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                stack.push(path);
            } else if metadata.is_file()
                && entry.file_name().to_string_lossy().eq_ignore_ascii_case("filehash.db")
                && path != own
            {
                let prefix = rel_prefix(root, path.parent().unwrap_or(root));
                result.push((prefix, path));
            }
        }
    }
    result.sort_by(|a, b| {
        a.0.split('/')
            .count()
            .cmp(&b.0.split('/').count())
            .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
    });
    result
}

/// 有上级库就向上并（本级 + 各级子库），否则把子库并进本级库。
/// 去掉 Windows 的 `\\?\` 前缀，日志里显示成普通路径。
fn plain_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let text = text.as_ref();
    let lower = text.to_ascii_lowercase();
    for prefix in [r"\\?\unc\", r"\??\unc\"] {
        if lower.starts_with(prefix) {
            let rest = &text[prefix.len()..];
            return PathBuf::from(format!(r"\\{rest}"));
        }
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        if rest.len() >= 2 && rest.as_bytes()[1] == b':' {
            return PathBuf::from(rest);
        }
    }
    PathBuf::from(text)
}

pub fn plan_merge(root: &Path, _deep: bool) -> Result<MergePlan, String> {
    let raw = root.to_path_buf();
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let root = plain_path(&root);
    if !root.is_dir() {
        return Err(format!(
            "目录不存在：{}（输入：{}）",
            root.display(),
            raw.display()
        ));
    }
    let own_db = root.join("filehash.db");
    Ok(MergePlan {
        target_root: root.clone(),
        target_db: own_db.clone(),
        sources: sub_dbs(&root, &own_db),
        filter_prefix: String::new(),
        delete_sources: true,
        upward: false,
    })
}

/// 大小写不敏感地去掉 `prefix/`；不匹配返回 None。
fn strip_rel_prefix(rel: &str, prefix: &str) -> Option<String> {
    let prefix = prefix.trim_matches('/').replace('\\', "/");
    if prefix.is_empty() {
        return Some(rel.replace('\\', "/"));
    }
    let rel_norm = rel.replace('\\', "/");
    let needle = format!("{prefix}/");
    if rel_norm.len() < needle.len() {
        return None;
    }
    let (head, tail) = rel_norm.split_at(needle.len());
    if head.eq_ignore_ascii_case(&needle) {
        Some(tail.to_string())
    } else {
        None
    }
}

fn upsert_row(
    target: &Connection,
    prefix: &str,
    rel: &str,
    sha: &str,
    size: Option<i64>,
    mtime: Option<f64>,
    last: Option<f64>,
    status: &str,
    source_scan: f64,
    target_scan: f64,
) -> Result<u8, String> {
    let rel_path = if prefix.is_empty() {
        rel.to_string()
    } else {
        format!("{prefix}/{rel}")
    };
    let existing = target
        .query_row(
            "SELECT id, sha256, file_size, mtime, last_hash_time, status
             FROM file_records WHERE rel_path = ?1",
            params![rel_path],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<f64>>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((id, old_sha, old_size, old_mtime, old_last, _old_status)) = existing else {
        target
            .execute(
                "INSERT INTO file_records(rel_path, sha256, file_size, mtime, last_hash_time, status)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![rel_path, sha, size, mtime, last, status],
            )
            .map_err(|error| error.to_string())?;
        return Ok(1);
    };
    let old_sha = old_sha.unwrap_or_default();
    let old_last = old_last.unwrap_or(0.0);
    let src_last = last.unwrap_or(0.0);
    let src_mtime = mtime.unwrap_or(0.0);
    let old_mtime_opt = old_mtime;
    let old_mtime = old_mtime_opt.unwrap_or(0.0);
    let newer = if (src_last - old_last).abs() > f64::EPSILON {
        src_last > old_last
    } else if (src_mtime - old_mtime).abs() > f64::EPSILON {
        src_mtime > old_mtime
    } else {
        source_scan > target_scan
    };
    if !newer {
        return Ok(3);
    }
    // 哈希值不许被空值覆盖；保留原哈希的校验时间
    let (new_sha, new_last) = if sha.is_empty() && !old_sha.is_empty() {
        (old_sha, Some(old_last))
    } else {
        (sha.to_string(), last)
    };
    let new_size = size.or(old_size);
    let new_mtime = mtime.or(old_mtime_opt);
    target
        .execute(
            "UPDATE file_records SET sha256=?1, file_size=?2, mtime=?3, last_hash_time=?4, status=?5
             WHERE id=?6",
            params![new_sha, new_size, new_mtime, new_last, status, id],
        )
        .map_err(|error| error.to_string())?;
    Ok(2)
}

fn merge_like_patterns(prefix: &str) -> Option<(String, String)> {
    let normalized = prefix.trim_matches(&['/', '\\'][..]).replace('\\', "/");
    if normalized.is_empty() {
        return None;
    }
    let backslash = normalized.replace('/', "\\");
    Some((
        format!("{}%", like_escape(&format!("{backslash}\\"))),
        format!("{}%", like_escape(&format!("{normalized}/"))),
    ))
}

type MergeSourceRow = (
    String,
    Option<String>,
    Option<i64>,
    Option<f64>,
    Option<f64>,
    Option<String>,
);

fn read_merge_source_rows(
    source: &Connection,
    filter_prefix: &str,
) -> Result<Vec<MergeSourceRow>, String> {
    let mut sql = String::from(
        "SELECT rel_path, sha256, file_size, mtime, last_hash_time, status
         FROM file_records",
    );
    let values = merge_like_patterns(filter_prefix);
    if values.is_some() {
        sql.push_str(
            " WHERE rel_path LIKE ?1 ESCAPE '\\'
              OR rel_path LIKE ?2 ESCAPE '\\'",
        );
    }
    let mut statement = source
        .prepare(&sql)
        .map_err(|error| error.to_string())?;
    let mapped = if let Some((backslash, slash)) = values {
        statement
            .query_map(params![backslash, slash], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<f64>>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())
    } else {
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<f64>>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())
    };
    mapped
}

fn merge_source_row_count(source_path: &Path, filter_prefix: &str) -> usize {
    let Ok(connection) =
        Connection::open_with_flags(source_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return 0;
    };
    let mut sql = String::from("SELECT COUNT(*) FROM file_records");
    let values = merge_like_patterns(filter_prefix);
    if values.is_some() {
        sql.push_str(
            " WHERE rel_path LIKE ?1 ESCAPE '\\'
              OR rel_path LIKE ?2 ESCAPE '\\'",
        );
    }
    let count = if let Some((backslash, slash)) = values {
        connection.query_row(&sql, params![backslash, slash], |row| row.get::<_, i64>(0))
    } else {
        connection.query_row(&sql, [], |row| row.get::<_, i64>(0))
    };
    count.unwrap_or(0).max(0) as usize
}

pub fn merge_dbs(plan: &MergePlan, log: &mut impl FnMut(String, u8)) -> Result<MergeSummary, String> {
    merge_dbs_with_progress(plan, log, &mut |_, _| {})
}

pub fn merge_dbs_with_progress(
    plan: &MergePlan,
    log: &mut impl FnMut(String, u8),
    progress: &mut impl FnMut(usize, usize),
) -> Result<MergeSummary, String> {
    if plan.sources.is_empty() {
        return Err("没有找到可合并的库（本级没有 filehash.db，子目录里也没有）。".into());
    }
    let mut target = Connection::open(&plan.target_db)
        .map_err(|error| format!("打开目标库失败：{error}"))?;
    target
        .execute_batch(SCHEMA)
        .map_err(|error| format!("初始化目标库失败：{error}"))?;
    let target_scan = db_scan_time(&target);
    let total_rows: usize = plan
        .sources
        .iter()
        .filter(|(_, source_path)| source_path != &plan.target_db)
        .map(|(_, source_path)| {
            merge_source_row_count(source_path, &plan.filter_prefix)
        })
        .sum();
    let mut done_rows = 0usize;
    progress(0, total_rows);
    let mut summary = MergeSummary::default();
    for (prefix, source_path) in &plan.sources {
        if source_path == &plan.target_db {
            continue;
        }
        log(
            format!(
                "合并 {} → {}（前缀 {}）",
                source_path.display(),
                plan.target_db.display(),
                if prefix.is_empty() { "—" } else { prefix }
            ),
            0,
        );
        let source = match Connection::open(source_path) {
            Ok(value) => value,
            Err(error) => {
                log(format!("  跳过：打开失败（{error}）"), 2);
                continue;
            }
        };
        let source_scan = db_scan_time(&source);
        let rows = read_merge_source_rows(&source, &plan.filter_prefix)?;
        drop(source);
        let mut local = (0usize, 0usize, 0usize);
        let mut outside = 0usize;
        let transaction = target
            .transaction()
            .map_err(|error| format!("开启事务失败：{error}"))?;
        for (rel, sha, size, mtime, last, status) in rows {
            done_rows += 1;
            progress(done_rows, total_rows);
            let Some(mapped_rel) = strip_rel_prefix(&rel, &plan.filter_prefix) else {
                outside += 1;
                continue;
            };
            match upsert_row(
                &transaction,
                prefix,
                &mapped_rel,
                &sha.unwrap_or_default(),
                size,
                mtime,
                last,
                &status.unwrap_or_else(|| "active".to_string()),
                source_scan,
                target_scan,
            )? {
                1 => local.0 += 1,
                2 => local.1 += 1,
                _ => local.2 += 1,
            }
        }
        transaction
            .commit()
            .map_err(|error| format!("提交失败：{error}"))?;
        summary.inserted += local.0;
        summary.updated += local.1;
        summary.skipped += local.2 + outside;
        if outside > 0 {
            log(format!("  范围外 {} 条（不属于目标目录，跳过）", outside), 0);
        }
        log(
            format!(
                "  新增 {}｜更新 {}｜跳过 {}",
                local.0, local.1, local.2
            ),
            0,
        );
        if plan.delete_sources {
            // 合并完删除来源库（-wal / -shm / -journal 一起删）
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let path = PathBuf::from(format!("{}{suffix}", source_path.display()));
                let _ = fs::remove_file(path);
            }
            summary.removed += 1;
        } else {
            log("  保留来源库（用上级库不删除上级库）".into(), 0);
        }
    }
    let started = now_secs();
    let _ = target.execute(
        "INSERT INTO scan_history(started_at, finished_at, op, status, total, processed, added, updated, removed, failed)
         VALUES(?1, ?2, 'merge', 'done', ?3, ?4, ?5, ?6, ?7, 0)",
        params![
            started,
            now_secs(),
            summary.inserted + summary.updated,
            summary.inserted + summary.updated,
            summary.inserted,
            summary.updated,
            summary.removed
        ],
    );
    log(
        format!(
            "合并完成：新增 {}｜更新 {}｜跳过 {}｜删除来源库 {} 个",
            summary.inserted, summary.updated, summary.skipped, summary.removed
        ),
        1,
    );
    Ok(summary)
}

pub fn run(options: Options, log: &mut impl FnMut(String, u8)) -> Result<Summary, String> {
    clear_cancel();
    run_with_progress(options, log, &mut |_, _| {})
}

pub fn run_with_progress(
    options: Options,
    log: &mut impl FnMut(String, u8),
    progress: &mut impl FnMut(usize, usize),
) -> Result<Summary, String> {
    if !options.source.is_dir() {
        return Err(format!("源目录不存在：{}", options.source.display()));
    }
    let db_path = if options.db.as_os_str().is_empty() {
        options.source.join("filehash.db")
    } else {
        options.db.clone()
    };
    let writable = options.mode.writable();
    let hashing = options.mode.hashing();
    let connection = open_db(&db_path, writable)?;
    if writable {
        probe_write(&connection)?;
    }
    log(
        format!(
            "模式：{}（{}），库：{}",
            options.mode.name(),
            if writable { "改库" } else { "只读" },
            db_path.display()
        ),
        0,
    );
    log(
        format!(
            "扫描：{}（{}）",
            options.source.display(),
            if options.recursive {
                "递归所有子目录"
            } else {
                "仅当前层"
            }
        ),
        0,
    );
    if !writable && !db_path.is_file() {
        log(
            "库不存在：按空库比对（只读，不会创建 filehash.db）。".into(),
            0,
        );
    }

    let mut summary = Summary::default();
    if options.mode == Mode::Sample {
        return sample(
            &connection,
            &options.source,
            options.sample_percent.max(1),
            options.slow,
            log,
            progress,
        );
    }

    let mut files = walk(&options.source, options.recursive);
    // 库文件本身不算扫描对象（它就在源目录里）。
    files.retain(|(_, absolute, _, _)| absolute != &db_path);
    summary.files = files.len();
    if cancelled() {
        summary.cancelled = true;
        log("已停止：目录枚举阶段取消。".into(), 1);
        return Ok(summary);
    }
    if files.is_empty() {
        log("未找到文件。".into(), 0);
        progress(0, 0);
        return Ok(summary);
    }
    log(format!("共 {} 个文件，开始比对…", files.len()), 0);
    let total_files = files.len();
    progress(0, total_files);

    // ---- 阶段 2：枚举结果先写 TEMP seen，再用一条 LEFT JOIN 生成 todo ----
    // 对齐 Python 版：不再对每个文件执行一次 SELECT，而是让 SQLite 一次算完。
    connection
        .execute_batch(
            "PRAGMA temp_store=FILE;
             PRAGMA cache_size=-32000;
             DROP TABLE IF EXISTS seen;
             DROP TABLE IF EXISTS todo;
             CREATE TEMP TABLE seen(
                 rel_path TEXT COLLATE NOCASE PRIMARY KEY,
                 file_size INTEGER,
                 mtime REAL
             );",
        )
        .map_err(|error| format!("创建临时表失败：{error}"))?;

    {
        let tx = connection
            .unchecked_transaction()
            .map_err(|error| format!("开启临时表事务失败：{error}"))?;
        {
            let mut insert_seen = tx
                .prepare(
                    "INSERT OR IGNORE INTO seen(rel_path, file_size, mtime)
                     VALUES(?1,?2,?3)",
                )
                .map_err(|error| format!("准备临时表写入失败：{error}"))?;
            for (rel, _, size, mtime) in &files {
                insert_seen
                    .execute(params![rel, *size as i64, mtime])
                    .map_err(|error| format!("写临时表失败：{error}"))?;
            }
        }
        tx.commit()
            .map_err(|error| format!("提交临时表失败：{error}"))?;
    }

    let seen_count: usize = connection
        .query_row("SELECT COUNT(*) FROM seen", [], |row| row.get::<_, i64>(0))
        .map_err(|error| format!("统计临时表失败：{error}"))? as usize;

    let mut todo_filter = String::new();
    if !hashing {
        // 和逐文件处理时的 size+mtime 判定严格对齐；库为空/字段为空也纳入处理。
        todo_filter.push_str(
            " WHERE r.id IS NULL
                OR r.status IS NULL OR r.status <> 'active'
                OR r.file_size IS NULL OR r.file_size <> s.file_size
                OR r.mtime IS NULL OR ABS(r.mtime - s.mtime) >= 1e-6",
        );
    }
    connection
        .execute_batch(&format!(
            "DROP TABLE IF EXISTS todo;
             CREATE TEMP TABLE todo AS
             SELECT s.rel_path AS p, s.file_size AS sz, s.mtime AS mt,
                    r.id AS rid, r.sha256 AS sha, r.file_size AS osz,
                    r.mtime AS omt, r.status AS st, r.last_hash_time AS lst
             FROM seen s LEFT JOIN file_records r
               ON r.rel_path = s.rel_path{todo_filter};"
        ))
        .map_err(|error| format!("创建比对临时表失败：{error}"))?;

    let todo_n: usize = connection
        .query_row("SELECT COUNT(*) FROM todo", [], |row| row.get::<_, i64>(0))
        .map_err(|error| format!("统计比对结果失败：{error}"))? as usize;
    if hashing {
        log(format!("比对完成：{todo_n} 个文件要读"), 0);
    } else {
        summary.same = seen_count.saturating_sub(todo_n);
        log(
            format!("比对完成：{todo_n} 条有差异，{} 条一致", summary.same),
            0,
        );
    }
    let progress_base = if hashing {
        0
    } else {
        seen_count.saturating_sub(todo_n)
    };

    // 临时表已拿到全部元数据，files 先释放（10 万条路径也要占内存）。
    drop(files);

    let mut transaction = if writable {
        Some(
            connection
                .unchecked_transaction()
                .map_err(|error| format!("开启事务失败：{error}"))?,
        )
    } else {
        None
    };
    let mut pending = 0usize;

    let mut insert_stmt = if writable {
        Some(
            connection
                .prepare_cached(
                    "INSERT OR REPLACE INTO file_records
                     (rel_path, sha256, file_size, mtime, last_hash_time, status)
                     VALUES(?1,?2,?3,?4,?5,'active')",
                )
                .map_err(|error| format!("准备写入语句失败：{error}"))?,
        )
    } else {
        None
    };
    let mut restore_stmt = if writable {
        Some(
            connection
                .prepare_cached(
                    "UPDATE file_records SET status='active', sha256=?1, file_size=?2,
                     mtime=?3, last_hash_time=?4 WHERE id=?5",
                )
                .map_err(|error| format!("准备恢复语句失败：{error}"))?,
        )
    } else {
        None
    };
    let mut update_hash_stmt = if writable {
        Some(
            connection
                .prepare_cached(
                    "UPDATE file_records SET sha256=?1, file_size=?2, mtime=?3,
                     last_hash_time=?4 WHERE id=?5",
                )
                .map_err(|error| format!("准备更新语句失败：{error}"))?,
        )
    } else {
        None
    };
    let mut update_quick_stmt = if writable {
        Some(
            connection
                .prepare_cached(
                    "UPDATE file_records SET sha256=NULL, file_size=?1, mtime=?2,
                     last_hash_time=NULL WHERE id=?3",
                )
                .map_err(|error| format!("准备更新语句失败：{error}"))?,
        )
    } else {
        None
    };
    let mut update_meta_stmt = if writable {
        Some(
            connection
                .prepare_cached(
                    "UPDATE file_records SET file_size=?1, mtime=?2, last_hash_time=?3
                     WHERE id=?4",
                )
                .map_err(|error| format!("准备更新语句失败：{error}"))?,
        )
    } else {
        None
    };
    let mut delete_stmt = if writable {
        Some(
            connection
                .prepare_cached("DELETE FROM file_records WHERE id=?1")
                .map_err(|error| format!("准备删除语句失败：{error}"))?,
        )
    } else {
        None
    };

    macro_rules! maybe_commit {
        () => {{
            if pending >= 2000 {
                if let Some(tx) = transaction.take() {
                    tx.commit()
                        .map_err(|error| format!("提交失败：{error}"))?;
                }
                transaction = Some(
                    connection
                        .unchecked_transaction()
                        .map_err(|error| format!("开启事务失败：{error}"))?,
                );
                pending = 0;
            }
        }};
    }

    let mut last_rowid = 0i64;
    let mut processed = 0usize;
    loop {
        if cancelled() {
            summary.cancelled = true;
            break;
        }
        let chunk: Vec<(i64, TodoRow)> = {
            let mut statement = connection
                .prepare(
                    "SELECT rowid, p, sz, mt, rid, sha, osz, omt, st, lst
                     FROM todo WHERE rowid > ?1 ORDER BY rowid LIMIT 2000",
                )
                .map_err(|error| format!("读取比对结果失败：{error}"))?;
            let rows = statement
                .query_map(params![last_rowid], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        TodoRow {
                            rel: row.get(1)?,
                            size: row.get(2)?,
                            mtime: row.get(3)?,
                            id: row.get(4)?,
                            sha256: row.get(5)?,
                            old_size: row.get(6)?,
                            old_mtime: row.get(7)?,
                            status: row.get(8)?,
                            last: row.get(9)?,
                        },
                    ))
                })
                .map_err(|error| format!("读取比对结果失败：{error}"))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|error| format!("读取比对结果失败：{error}"))?);
            }
            out
        };
        if chunk.is_empty() {
            break;
        }
        last_rowid = chunk
            .last()
            .map(|(rowid, _)| *rowid)
            .unwrap_or(last_rowid);

        for (_, row) in chunk {
            processed += 1;
            progress(progress_base + processed, total_files);
            let rel = row.rel.as_str();
            let size = row.size;
            let mtime = row.mtime;
            let same = row.old_size == Some(size)
                && row
                    .old_mtime
                    .map(|value| (value - mtime).abs() < 1e-6)
                    .unwrap_or(false);

            if row.id.is_none() {
                // 新增
                let mut digest: Option<String> = None;
                if hashing {
                    match sha256_file_paced(&options.source.join(rel), options.slow) {
                        Ok(value) => {
                            summary.hashed += 1;
                            digest = Some(value);
                        }
                        Err(error) => {
                            summary.errors += 1;
                            log(format!("[跳过文件] {rel}：{error}"), 2);
                            continue;
                        }
                    }
                }
                summary.new += 1;
                let last = if digest.is_some() { Some(now_secs()) } else { None };
                summary.rows.push(DiffRow {
                    root: String::new(), kind: DiffKind::New,
                    rel_path: rel.to_string(),
                    size: Some(size as u64),
                    mtime: Some(mtime),
                    last_hash_time: last,
                    sha256: digest.clone(),
                    note: if digest.is_some() { "已计算哈希" } else { "未算哈希" }.into(),
                });
                if let Some(statement) = insert_stmt.as_mut() {
                    statement
                        .execute(params![rel, digest, size, mtime, last])
                        .map_err(|error| format!("写记录失败：{error}"))?;
                    pending += 1;
                }
                log(
                    format!(
                        "新增　{rel}（{}）",
                        if let Some(value) = &digest {
                            format!("sha256 {}", short_sha(value))
                        } else {
                            "未算哈希".to_string()
                        }
                    ),
                    0,
                );
                maybe_commit!();
                continue;
            }

            let id = row.id.unwrap_or_default();
            let status = row.status.as_deref().unwrap_or("");
            if status != "active" {
                // 旧版遗留的 deleted 记录：文件又出现 → 恢复
                summary.restored += 1;
                let mut digest = row.sha256.clone();
                if hashing {
                    match sha256_file_paced(&options.source.join(rel), options.slow) {
                        Ok(value) => {
                            summary.hashed += 1;
                            digest = Some(value);
                        }
                        Err(error) => {
                            summary.errors += 1;
                            log(format!("[跳过文件] {rel}：{error}"), 2);
                            continue;
                        }
                    }
                }
                let last = if hashing { Some(now_secs()) } else { row.last };
                if let Some(statement) = restore_stmt.as_mut() {
                    statement
                        .execute(params![digest.clone(), size, mtime, last, id])
                        .map_err(|error| format!("写记录失败：{error}"))?;
                    pending += 1;
                }
                summary.rows.push(DiffRow {
                    root: String::new(), kind: DiffKind::Restored,
                    rel_path: rel.to_string(),
                    size: Some(size as u64),
                    mtime: Some(mtime),
                    last_hash_time: last,
                    sha256: digest,
                    note: "文件重新出现".into(),
                });
                log(format!("恢复　{rel}"), 0);
                maybe_commit!();
                continue;
            }

            if hashing {
                let digest = match sha256_file_paced(&options.source.join(rel), options.slow) {
                    Ok(value) => {
                        summary.hashed += 1;
                        value
                    }
                    Err(error) => {
                        summary.errors += 1;
                        log(format!("[跳过文件] {rel}：{error}"), 2);
                        continue;
                    }
                };
                // 空字符串与 NULL 都算「库内缺哈希」（旧库可能写过 ''）。
                let stored_hash = row.sha256.as_deref().unwrap_or("").trim().to_string();
                if stored_hash.is_empty() {
                    let old_size = row.old_size.map(|value| value.max(0) as u64);
                    let new_size = size.max(0) as u64;
                    // 缺哈希时没法比对内容，但大小变了就说明文件已经不是库里
                    // 记录的那一份（典型的「快速建档后改了文件再完整建档」），
                    // 必须报「变更」；只有大小一致（或库内大小未知）才归「补哈希」。
                    if missing_hash_size_changed(old_size, new_size) {
                        summary.changed += 1;
                        if let Some(statement) = update_hash_stmt.as_mut() {
                            statement
                                .execute(params![digest.clone(), size, mtime, now_secs(), id])
                                .map_err(|error| format!("写记录失败：{error}"))?;
                            pending += 1;
                        }
                        let detail = change_detail(old_size, Some(new_size), row.old_mtime, Some(mtime));
                        summary.rows.push(DiffRow {
                            root: String::new(), kind: DiffKind::Changed,
                            rel_path: rel.to_string(),
                            size: Some(new_size),
                            mtime: Some(mtime),
                            last_hash_time: Some(now_secs()),
                            sha256: Some(digest.clone()),
                            note: if detail.is_empty() {
                                "库内缺哈希 · 大小已变，内容未验证".into()
                            } else {
                                format!("库内缺哈希 · {detail}")
                            },
                        });
                        log(
                            format!(
                                "变更　{rel}（库内缺哈希，无法比对内容{}）",
                                if detail.is_empty() {
                                    String::new()
                                } else {
                                    format!("，{detail}")
                                }
                            ),
                            2,
                        );
                        maybe_commit!();
                        continue;
                    }
                    summary.filled += 1;
                    if let Some(statement) = update_hash_stmt.as_mut() {
                        statement
                            .execute(params![digest.clone(), size, mtime, now_secs(), id])
                            .map_err(|error| format!("写记录失败：{error}"))?;
                        pending += 1;
                    }
                    // 大小没变但修改时间变了的，也留一句提示：内容没法验证。
                    let time_detail = change_detail(None, None, row.old_mtime, Some(mtime));
                    summary.rows.push(DiffRow {
                        root: String::new(), kind: DiffKind::Filled,
                        rel_path: rel.to_string(),
                        size: Some(new_size),
                        mtime: Some(mtime),
                        last_hash_time: Some(now_secs()),
                        sha256: Some(digest.clone()),
                        note: if time_detail.is_empty() {
                            "库内缺哈希".into()
                        } else {
                            format!("库内缺哈希 · {time_detail}")
                        },
                    });
                    log(format!("补哈希　{rel}"), 0);
                    maybe_commit!();
                    continue;
                }
                if stored_hash.eq_ignore_ascii_case(&digest) {
                    summary.same += 1;
                    if !same {
                        // 内容一致，只是复制/恢复导致大小或时间变了：静默刷新
                        if let Some(statement) = update_meta_stmt.as_mut() {
                            statement
                                .execute(params![size, mtime, now_secs(), id])
                                .map_err(|error| format!("写记录失败：{error}"))?;
                            pending += 1;
                        }
                    }
                    maybe_commit!();
                    continue;
                }
                summary.changed += 1;
                if let Some(statement) = update_hash_stmt.as_mut() {
                    statement
                        .execute(params![digest.clone(), size, mtime, now_secs(), id])
                        .map_err(|error| format!("写记录失败：{error}"))?;
                    pending += 1;
                }
                summary.rows.push(DiffRow {
                    root: String::new(), kind: DiffKind::Changed,
                    rel_path: rel.to_string(),
                    size: Some(size as u64),
                    mtime: Some(mtime),
                    last_hash_time: Some(now_secs()),
                    sha256: Some(digest.clone()),
                    note: {
                        let detail = change_detail(
                            row.old_size.map(|value| value.max(0) as u64),
                            Some(size.max(0) as u64),
                            row.old_mtime,
                            Some(mtime),
                        );
                        if detail.is_empty() { "内容变化".into() } else { detail }
                    },
                });
                log(
                    format!(
                        "变更　{rel}（sha256 {} → {}）",
                        row.sha256
                            .as_deref()
                            .map(short_sha)
                            .unwrap_or_else(|| "无".into()),
                        short_sha(&digest)
                    ),
                    2,
                );
                maybe_commit!();
                continue;
            }

            // 不算哈希：size + mtime 判断。todo 里只会有差异行，这里的 same
            // 理论上不会命中；保留判断是为了防止浮点/空值边界漏网。
            if same {
                continue;
            }
            summary.changed += 1;
            if let Some(statement) = update_quick_stmt.as_mut() {
                statement
                    .execute(params![size, mtime, id])
                    .map_err(|error| format!("写记录失败：{error}"))?;
                pending += 1;
            }
            summary.rows.push(DiffRow {
                root: String::new(), kind: DiffKind::Changed,
                rel_path: rel.to_string(),
                size: Some(size as u64),
                mtime: Some(mtime),
                last_hash_time: None,
                sha256: None,
                note: {
                    let detail = change_detail(
                        row.old_size.map(|value| value.max(0) as u64),
                        Some(size.max(0) as u64),
                        row.old_mtime,
                        Some(mtime),
                    );
                    if detail.is_empty() { "内容变化".into() } else { detail }
                },
            });
            log(format!("变更　{rel}（大小或修改时间不同）"), 2);
            maybe_commit!();
        }
    }
    summary.processed = summary.same + processed;
    if summary.cancelled {
        log(
            format!(
                "已停止：已扫描 {}/{} 个文件，结果保留为部分数据。",
                summary.processed, total_files
            ),
            1,
        );
    } else {
        progress(total_files, total_files);
    }

    // 库里存在、磁盘上已没有的记录（用 TEMP seen 做反连接，不再全表装 HashSet）
    let mut missing_rows = Vec::new();
    if !summary.cancelled {
        {
        let mut statement = connection
            .prepare(
                "SELECT id, rel_path, sha256, file_size, mtime, last_hash_time
                 FROM file_records
                 WHERE (status IS NULL OR status<>'deleted')
                   AND rel_path NOT IN (SELECT rel_path FROM seen)",
            )
            .map_err(|error| format!("查询库记录失败：{error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                    row.get::<_, Option<f64>>(5)?,
                ))
            })
            .map_err(|error| format!("读取库记录失败：{error}"))?;
        for row in rows.flatten() {
            missing_rows.push(row);
        }
    }
    for (id, rel, sha, size, mtime, last) in missing_rows {
        summary.missing += 1;
        summary.rows.push(DiffRow {
            root: String::new(), kind: DiffKind::Missing,
            rel_path: rel.clone(),
            size: size.map(|value| value as u64),
            mtime,
            last_hash_time: last,
            sha256: sha,
            note: "磁盘上已不存在".into(),
        });
        log(format!("缺失　{rel}"), 2);
        if writable {
            if let Some(statement) = delete_stmt.as_mut() {
                statement
                    .execute(params![id])
                    .map_err(|error| format!("删除记录失败：{error}"))?;
                pending += 1;
            }
        }
    }
    }

    drop(insert_stmt);
    drop(restore_stmt);
    drop(update_hash_stmt);
    drop(update_quick_stmt);
    drop(update_meta_stmt);
    drop(delete_stmt);

    if let Some(tx) = transaction.take() {
        tx.commit().map_err(|error| format!("提交失败：{error}"))?;
        let _ = pending;
        let status = if summary.cancelled {
            "cancelled"
        } else if summary.errors > 0 {
            "partial"
        } else {
            "done"
        };
        let _ = record_history(&connection, options.mode, &summary, status);
    }

    log(
        if summary.cancelled {
            format!(
                "已停止：文件 {} 个｜已处理差异 新增 {}｜变更 {}｜补哈希 {}｜失败 {}",
                summary.files,
                summary.new,
                summary.changed,
                summary.filled,
                summary.errors
            )
        } else {
            format!(
                "完成：文件 {} 个｜新增 {}｜变更 {}｜缺失 {}｜补哈希 {}｜一致 {}｜失败 {}",
                summary.files,
                summary.new,
                summary.changed,
                summary.missing,
                summary.filled,
                summary.same,
                summary.errors
            )
        },
        if summary.errors > 0 { 2 } else { 1 },
    );
    Ok(summary)
}

/// 库内抽查：从库里已算哈希的记录随机抽取，按文件体积百分比近似选样。
fn sample(
    connection: &Connection,
    root: &Path,
    percent: usize,
    slow: bool,
    log: &mut impl FnMut(String, u8),
    progress: &mut impl FnMut(usize, usize),
) -> Result<Summary, String> {
    log(
        format!("正在读取库内已哈希记录并抽取 {percent}%…"),
        0,
    );
    let mut statement = connection
        .prepare(
            "SELECT rel_path, sha256, file_size FROM file_records
             WHERE sha256 IS NOT NULL AND (status IS NULL OR status='active')
             ORDER BY file_size, rel_path",
        )
        .map_err(|error| format!("查询失败：{error}"))?;
    let rows: Vec<(String, String, i64)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(|error| format!("读取失败：{error}"))?
        .flatten()
        .collect();
    if rows.is_empty() {
        return Err("库里没有已计算哈希的记录，请先做一次完整建档。".into());
    }
    let percent = percent.clamp(1, 100);
    let total_bytes: u64 = rows
        .iter()
        .map(|(_, _, size)| (*size).max(0) as u64)
        .sum();
    let target_bytes = ((total_bytes as u128 * percent as u128 + 99) / 100) as u64;

    // 用时间做种子的 xorshift 洗牌，避免额外依赖；同一批记录不会总抽到固定位置。
    let mut order: Vec<usize> = (0..rows.len()).collect();
    let mut state = (now_secs().to_bits() ^ (rows.len() as u64).rotate_left(17) ^ 0x9e37_79b9_7f4a_7c15)
        .max(1);
    for index in (1..order.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let swap = (state % (index as u64 + 1)) as usize;
        order.swap(index, swap);
    }

    let mut picked: Vec<usize> = Vec::new();
    let mut picked_bytes = 0u64;
    if total_bytes == 0 {
        // 全是 0 字节文件时按条数近似，至少抽一条。
        let count = ((rows.len() * percent + 99) / 100).max(1);
        picked.extend(order.into_iter().take(count));
    } else {
        for index in order {
            if !picked.is_empty() && picked_bytes >= target_bytes.max(1) {
                break;
            }
            picked_bytes = picked_bytes.saturating_add(rows[index].2.max(0) as u64);
            picked.push(index);
        }
    }
    if picked.is_empty() {
        picked.push(0);
        picked_bytes = rows[0].2.max(0) as u64;
    }

    let mut summary = Summary::default();
    // 抽查结果只保留差异。一致文件本来就不在结果表显示；大库抽查时若把
    // 几十万条 Same 也塞进 rows，会白占大量内存，收尾还要再遍历丢弃。
    // 逐条日志同样限流：坏库/断开的盘可能整批读取失败，避免把 UI 日志刷爆。
    const SAMPLE_DETAIL_LOGS: usize = 100;
    let mut changed_logs = 0usize;
    let mut missing_logs = 0usize;
    log(
        format!(
            "从 {} 条已哈希记录中抽取 {} 条（按体积 {}%，约 {} / {}）…",
            rows.len(),
            picked.len(),
            percent,
            sample_size_text(picked_bytes),
            sample_size_text(total_bytes)
        ),
        0,
    );
    let picked_total = picked.len();
    progress(0, picked_total);
    for (done, position) in picked.into_iter().enumerate() {
        if cancelled() {
            summary.cancelled = true;
            break;
        }
        progress(done + 1, picked_total);
        let (rel, expected, size) = &rows[position];
        let absolute = root.join(rel.replace('\\', std::path::MAIN_SEPARATOR_STR));
        summary.files += 1;
        match sha256_file_paced_inner(&absolute, slow, true) {
            Ok(Some(digest)) => {
                summary.hashed += 1;
                if &digest == expected {
                    summary.same += 1;
                    // 一致项不进入结果表：这里不创建 DiffRow，库越大收益越明显。
                } else {
                    summary.changed += 1;
                    summary.rows.push(DiffRow {
                        root: String::new(), kind: DiffKind::Changed,
                        rel_path: rel.clone(),
                        size: Some(*size as u64),
                        mtime: None,
                        last_hash_time: Some(now_secs()),
                        sha256: Some(digest.clone()),
                        note: "抽查内容变化".into(),
                    });
                    if changed_logs < SAMPLE_DETAIL_LOGS {
                        log(
                            format!(
                                "内容变化　{rel}（{} 字节，{} → {}）",
                                size,
                                short_sha(expected),
                                short_sha(&digest)
                            ),
                            2,
                        );
                        changed_logs += 1;
                        if changed_logs == SAMPLE_DETAIL_LOGS {
                            log(
                                format!(
                                    "…内容变化较多，后续只计数；全部 {} 条差异仍会保留在结果表。",
                                    summary.changed
                                ),
                                0,
                            );
                        }
                    }
                }
            }
            // 点「停止」时当前文件还没读完：不算差异、不算读取失败，
            // 保留已经跑完的统计，按已停止收尾。
            Ok(None) => {
                summary.cancelled = true;
                break;
            }
            Err(error) => {
                summary.errors += 1;
                summary.missing += 1;
                summary.rows.push(DiffRow {
                    root: String::new(), kind: DiffKind::Missing,
                    rel_path: rel.clone(),
                    size: Some(*size as u64),
                    mtime: None,
                    last_hash_time: None,
                    sha256: None,
                    note: format!("抽查读取失败：{error}"),
                });
                if missing_logs < SAMPLE_DETAIL_LOGS {
                    log(format!("读取失败　{rel}：{error}"), 2);
                    missing_logs += 1;
                    if missing_logs == SAMPLE_DETAIL_LOGS {
                        log(
                            format!(
                                "…读取失败较多，后续只计数；全部 {} 条失败仍会保留在结果表。",
                                summary.errors
                            ),
                            0,
                        );
                    }
                }
            }
        }
    }
    summary.processed = summary.files;
    log(
        if summary.cancelled {
            format!(
                "抽查已停止：已处理 {} 条｜一致 {}｜内容变化 {}｜读取失败 {}",
                summary.files, summary.same, summary.changed, summary.errors
            )
        } else {
            format!(
                "抽查完成：{} 条｜一致 {}｜内容变化 {}｜读取失败 {}",
                summary.files, summary.same, summary.changed, summary.errors
            )
        },
        1,
    );
    Ok(summary)
}

fn sample_size_text(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ft-hash-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 典型现场：先快速建档（不算哈希），然后给文件加了内容，再完整建档。
    /// 库里没有旧哈希可比，但大小确实变了 → 必须报「变更」，不能算「补哈希」。
    #[test]
    fn missing_hash_with_size_change_is_changed() {
        let dir = temp_dir("size-change");
        let file = dir.join("a.txt");
        fs::write(&file, b"abc").unwrap();
        let quiet = &mut |_: String, _: u8| {};
        let quick = run(
            Options {
                source: dir.clone(),
                db: PathBuf::new(),
                mode: Mode::Quick,
                recursive: false,
                sample_percent: 0,
                slow: false,
            },
            quiet,
        )
        .unwrap();
        assert_eq!(quick.new, 1);

        fs::write(&file, b"abcdef").unwrap();
        let full = run(
            Options {
                source: dir.clone(),
                db: PathBuf::new(),
                mode: Mode::Full,
                recursive: false,
                sample_percent: 0,
                slow: false,
            },
            quiet,
        )
        .unwrap();
        assert_eq!(full.changed, 1, "大小变了必须归变更");
        assert_eq!(full.filled, 0, "缺哈希但大小变了不能归补哈希");
        let row = full
            .rows
            .iter()
            .find(|row| row.kind == DiffKind::Changed)
            .expect("changed row");
        assert!(row.note.contains("库内缺哈希"), "note={}", row.note);
        assert!(row.note.contains("大小"), "note={}", row.note);
        fs::remove_dir_all(&dir).ok();
    }

    /// 大小没变、只是库里缺哈希：这才是真正的「补哈希」。
    #[test]
    fn missing_hash_with_same_size_is_filled() {
        let dir = temp_dir("same-size");
        fs::write(dir.join("b.txt"), b"abc").unwrap();
        let quiet = &mut |_: String, _: u8| {};
        run(
            Options {
                source: dir.clone(),
                db: PathBuf::new(),
                mode: Mode::Quick,
                recursive: false,
                sample_percent: 0,
                slow: false,
            },
            quiet,
        )
        .unwrap();
        let full = run(
            Options {
                source: dir.clone(),
                db: PathBuf::new(),
                mode: Mode::Full,
                recursive: false,
                sample_percent: 0,
                slow: false,
            },
            quiet,
        )
        .unwrap();
        assert_eq!(full.filled, 1);
        assert_eq!(full.changed, 0);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_hash_size_check_ignores_unknown_old_size() {
        // 旧库没有 file_size 时不判变更，避免整库误报。
        assert!(!missing_hash_size_changed(None, 10));
        assert!(!missing_hash_size_changed(Some(10), 10));
        assert!(missing_hash_size_changed(Some(9), 10));
    }

    #[test]
    fn plain_path_restores_unc_and_drive_prefixes() {
        assert_eq!(
            plain_path(Path::new(
                r"\\?\UNC\192.168.100.5\海量3\摄影归档-2025\a3-2025"
            )),
            PathBuf::from(r"\\192.168.100.5\海量3\摄影归档-2025\a3-2025")
        );
        assert_eq!(
            plain_path(Path::new(r"\\?\D:\code\fileTools")),
            PathBuf::from(r"D:\code\fileTools")
        );
        assert_eq!(
            plain_path(Path::new(r"\\?\Volume{abc}\dir")),
            PathBuf::from(r"\\?\Volume{abc}\dir")
        );
    }

    #[test]
    fn merges_sub_dbs_and_exports_csv() {
        let dir = temp_dir("merge");
        fs::create_dir_all(dir.join("sub1")).unwrap();
        fs::create_dir_all(dir.join("sub2")).unwrap();
        fs::write(dir.join("sub1").join("b.txt"), b"bb").unwrap();
        fs::write(dir.join("sub2").join("c.txt"), b"ccc").unwrap();
        let quiet = &mut |_: String, _: u8| {};
        for name in ["sub1", "sub2"] {
            let summary = run(
                Options {
                    source: dir.join(name),
                    db: PathBuf::new(),
                    mode: Mode::Quick,
                    recursive: false,
                    sample_percent: 0,
                    slow: false,
                },
                quiet,
            )
            .unwrap();
            assert_eq!(summary.new, 1);
        }
        let plan = plan_merge(&dir, true).unwrap();
        assert!(!plan.upward);
        assert_eq!(plan.sources.len(), 2);
        let merged = merge_dbs(&plan, quiet).unwrap();
        assert_eq!(merged.inserted, 2);
        assert_eq!(merged.removed, 2);
        assert!(!dir.join("sub1").join("filehash.db").exists());

        let csv = dir.join("out.csv");
        let count = export_csv(&dir.join("filehash.db"), Some(&dir), &csv).unwrap();
        assert_eq!(count, 2);
        let text = fs::read_to_string(&csv).unwrap();
        assert!(text.starts_with('\u{feff}'));
        assert!(text.contains("sub1/b.txt"));
        assert!(text.contains("sub2/c.txt"));
        assert!(text.contains("有效"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn parent_merge_filters_subtree_and_keeps_hash() {
        let dir = temp_dir("parent-merge");
        let parent = dir.join("parent");
        let child = parent.join("sub");
        fs::create_dir_all(&child).unwrap();
        fs::write(parent.join("unrelated.txt"), b"outside").unwrap();
        fs::write(child.join("a.txt"), b"hello").unwrap();
        fs::write(child.join("extra.txt"), b"extra").unwrap();
        let quiet = &mut |_: String, _: u8| {};
        run(
            Options {
                source: parent.clone(),
                db: PathBuf::new(),
                mode: Mode::Full,
                recursive: true,
                sample_percent: 0,
                slow: false,
            },
            quiet,
        )
        .unwrap();
        run(
            Options {
                source: child.clone(),
                db: PathBuf::new(),
                mode: Mode::Full,
                recursive: true,
                sample_percent: 0,
                slow: false,
            },
            quiet,
        )
        .unwrap();
        let child_db = child.join("filehash.db");
        let original: String = Connection::open(&child_db)
            .unwrap()
            .query_row(
                "SELECT sha256 FROM file_records WHERE rel_path='a.txt'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // 上级库里的 a.txt 更新但没算哈希；合并后不能用空值盖掉目标库哈希。
        Connection::open(parent.join("filehash.db"))
            .unwrap()
            .execute(
                "UPDATE file_records SET sha256='', file_size=999, last_hash_time=9999999999
                 WHERE rel_path='sub/a.txt'",
                [],
            )
            .unwrap();
        let plan = MergePlan {
            target_root: child.clone(),
            target_db: child_db.clone(),
            sources: vec![(String::new(), parent.join("filehash.db"))],
            filter_prefix: "sub".into(),
            delete_sources: false,
            upward: true,
        };
        merge_dbs(&plan, quiet).unwrap();
        let conn = Connection::open(&child_db).unwrap();
        let sha: String = conn
            .query_row(
                "SELECT sha256 FROM file_records WHERE rel_path='a.txt'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sha, original, "空哈希不能覆盖已有哈希");
        let outside: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_records WHERE rel_path='unrelated.txt'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(outside, 0, "上级库里目标目录之外的记录不能进来");
        assert!(parent.join("filehash.db").is_file(), "用上级库不能删除上级库");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn read_only_scans_work_without_db() {
        let dir = temp_dir("readonly-nodb");
        fs::write(dir.join("a.txt"), b"hello").unwrap();
        let db = dir.join("filehash.db");
        let log = &mut |_: String, _: u8| {};

        let precheck = run(
            Options {
                source: dir.clone(),
                db: db.clone(),
                mode: Mode::Precheck,
                recursive: false,
                sample_percent: 0,
                slow: false,
            },
            log,
        )
        .unwrap();
        assert_eq!(precheck.files, 1);
        assert_eq!(precheck.new, 1);
        assert!(precheck.rows[0].sha256.is_none());
        assert!(!db.exists(), "只读扫描不能创建库文件");

        let verify = run(
            Options {
                source: dir.clone(),
                db: db.clone(),
                mode: Mode::Verify,
                recursive: false,
                sample_percent: 0,
                slow: false,
            },
            log,
        )
        .unwrap();
        assert_eq!(verify.new, 1);
        assert!(verify.rows[0].sha256.is_some());
        assert!(!db.exists(), "只读扫描不能创建库文件");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn creates_db_and_detects_changes() {
        let dir = temp_dir("scan");
        fs::write(dir.join("a.txt"), b"hello").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("b.txt"), b"world").unwrap();
        let log = &mut |_: String, _: u8| {};
        let mut summary = run(
            Options {
                source: dir.clone(),
                db: PathBuf::new(),
                mode: Mode::Full,
                recursive: true,
                sample_percent: 10,
                slow: false,
            },
            log,
        )
        .unwrap();
        assert_eq!(summary.files, 2);
        assert_eq!(summary.new, 2);
        assert_eq!(summary.hashed, 2);

        // 再扫一次：全部一致
        summary = run(
            Options {
                source: dir.clone(),
                db: PathBuf::new(),
                mode: Mode::Full,
                recursive: true,
                sample_percent: 10,
                slow: false,
            },
            log,
        )
        .unwrap();
        assert_eq!(summary.new, 0);
        assert_eq!(summary.same, 2);

        // 改内容但保持大小：完整检查必须发现
        fs::write(dir.join("a.txt"), b"HELLO").unwrap();
        summary = run(
            Options {
                source: dir.clone(),
                db: PathBuf::new(),
                mode: Mode::Verify,
                recursive: true,
                sample_percent: 10,
                slow: false,
            },
            log,
        )
        .unwrap();
        assert_eq!(summary.changed, 1);

        // 删文件：写库模式要删记录，只读模式只报缺失
        fs::remove_file(dir.join("sub").join("b.txt")).unwrap();
        summary = run(
            Options {
                source: dir.clone(),
                db: PathBuf::new(),
                mode: Mode::Precheck,
                recursive: true,
                sample_percent: 10,
                slow: false,
            },
            log,
        )
        .unwrap();
        assert_eq!(summary.missing, 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn quick_mode_clears_hash_on_change() {
        let dir = temp_dir("quick");
        fs::write(dir.join("a.txt"), b"12345").unwrap();
        let db = dir.join("filehash.db");
        let log = &mut |_: String, _: u8| {};
        run(
            Options {
                source: dir.clone(),
                db: db.clone(),
                mode: Mode::Full,
                recursive: false,
                sample_percent: 10,
                slow: false,
            },
            log,
        )
        .unwrap();
        fs::write(dir.join("a.txt"), b"123456").unwrap();
        let summary = run(
            Options {
                source: dir.clone(),
                db: db.clone(),
                mode: Mode::Quick,
                recursive: false,
                sample_percent: 10,
                slow: false,
            },
            log,
        )
        .unwrap();
        assert_eq!(summary.changed, 1);
        let connection = Connection::open(&db).unwrap();
        let digest: Option<String> = connection
            .query_row("SELECT sha256 FROM file_records WHERE rel_path='a.txt'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(digest.is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sample_finds_tampered_file() {
        let dir = temp_dir("sample");
        for index in 0..20 {
            fs::write(dir.join(format!("f{index:02}.bin")), vec![b'x'; 100 + index]).unwrap();
        }
        let db = dir.join("filehash.db");
        let log = &mut |_: String, _: u8| {};
        run(
            Options {
                source: dir.clone(),
                db: db.clone(),
                mode: Mode::Full,
                recursive: false,
                sample_percent: 10,
                slow: false,
            },
            log,
        )
        .unwrap();
        fs::write(dir.join("f10.bin"), vec![b'y'; 110]).unwrap();
        let summary = run(
            Options {
                source: dir.clone(),
                db,
                mode: Mode::Sample,
                recursive: false,
                sample_percent: 100,
                slow: false,
            },
            log,
        )
        .unwrap();
        assert!(summary.changed >= 1);
        assert!(summary
            .rows
            .iter()
            .all(|row| row.kind != DiffKind::Same));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sample_all_same_does_not_build_result_rows() {
        let dir = temp_dir("sample-same");
        for index in 0..12 {
            fs::write(dir.join(format!("f{index:02}.bin")), vec![b'x'; 80 + index]).unwrap();
        }
        let db = dir.join("filehash.db");
        let log = &mut |_: String, _: u8| {};
        run(
            Options {
                source: dir.clone(),
                db: db.clone(),
                mode: Mode::Full,
                recursive: false,
                sample_percent: 10,
                slow: false,
            },
            log,
        )
        .unwrap();
        let summary = run(
            Options {
                source: dir.clone(),
                db,
                mode: Mode::Sample,
                recursive: false,
                sample_percent: 100,
                slow: false,
            },
            log,
        )
        .unwrap();
        assert_eq!(summary.same, 12);
        assert_eq!(summary.changed, 0);
        assert_eq!(summary.errors, 0);
        assert!(
            summary.rows.is_empty(),
            "一致文件不应生成 DiffRow，否则大库抽查会白占内存"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn mirror_compare_reports_rows_and_hash_renames() {
        let left = temp_dir("mirror-left");
        let right = temp_dir("mirror-right");
        fs::write(left.join("a.txt"), b"same").unwrap();
        fs::write(left.join("only-left.txt"), b"left").unwrap();
        fs::write(right.join("renamed.txt"), b"same").unwrap();
        fs::write(right.join("only-right.txt"), b"right").unwrap();
        let log = &mut |_: String, _: u8| {};
        for dir in [&left, &right] {
            run(
                Options {
                    source: dir.to_path_buf(),
                    db: dir.join("filehash.db"),
                    mode: Mode::Full,
                    recursive: false,
                    sample_percent: 0,
                    slow: false,
                },
                log,
            )
            .unwrap();
        }
        let summary = compare_dbs(&left.join("filehash.db"), &right.join("filehash.db"), true).unwrap();
        assert_eq!(summary.left_records, 2);
        assert_eq!(summary.right_records, 2);
        assert_eq!(summary.left_only, 2);
        assert_eq!(summary.right_only, 2);
        assert_eq!(summary.same, 0);
        assert_eq!(summary.rows.len(), 4);
        assert!(summary.rows.iter().any(|row| row.kind == MirrorKind::OnlyLeft));
        assert!(summary.rows.iter().any(|row| row.kind == MirrorKind::OnlyRight));

        let by_hash =
            compare_dbs_by_hash(&left.join("filehash.db"), &right.join("filehash.db")).unwrap();
        assert_eq!(by_hash.same, 1);
        assert_eq!(by_hash.renamed, 1);
        assert_eq!(by_hash.left_only, 1);
        assert_eq!(by_hash.right_only, 1);
        assert_eq!(by_hash.rows.len(), 3);
        let _ = fs::remove_dir_all(left);
        let _ = fs::remove_dir_all(right);
    }

    #[test]
    fn mirror_compare_marks_equal_mtime_different_content_ambiguous() {
        let left = temp_dir("mirror-ambiguous-left");
        let right = temp_dir("mirror-ambiguous-right");
        fs::write(left.join("same.txt"), b"aaaa").unwrap();
        fs::write(right.join("same.txt"), b"bbbb").unwrap();
        let stamp = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for path in [left.join("same.txt"), right.join("same.txt")] {
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(stamp))
                .unwrap();
        }
        let log = &mut |_: String, _: u8| {};
        for dir in [&left, &right] {
            run(
                Options {
                    source: dir.to_path_buf(),
                    db: dir.join("filehash.db"),
                    mode: Mode::Full,
                    recursive: false,
                    sample_percent: 0,
                    slow: false,
                },
                log,
            )
            .unwrap();
        }
        let summary =
            compare_dbs(&left.join("filehash.db"), &right.join("filehash.db"), true).unwrap();
        assert_eq!(summary.ambiguous, 1);
        assert_eq!(summary.different, 0);
        assert_eq!(summary.update_left, 0);
        assert_eq!(summary.update_right, 0);
        let row = summary
            .rows
            .iter()
            .find(|row| row.left_rel == "same.txt")
            .unwrap();
        assert_eq!(row.kind, MirrorKind::Ambiguous);
        let _ = fs::remove_dir_all(left);
        let _ = fs::remove_dir_all(right);
    }

    #[test]
    fn scan_reports_progress_to_last_file() {
        let dir = temp_dir("scan-progress");
        fs::create_dir_all(&dir).unwrap();
        for index in 0..20 {
            fs::write(dir.join(format!("f{index:02}.txt")), b"progress").unwrap();
        }
        let db = dir.join("filehash.db");
        let mut updates = Vec::new();
        run_with_progress(
            Options {
                source: dir.clone(),
                db: db.clone(),
                mode: Mode::Full,
                recursive: false,
                sample_percent: 0,
                slow: false,
            },
            &mut |_: String, _: u8| {},
            &mut |done: usize, total: usize| updates.push((done, total)),
        )
        .unwrap();
        assert_eq!(updates.first().copied(), Some((0, 20)));
        assert_eq!(updates.last().copied(), Some((20, 20)));
        assert!(updates.len() >= 21, "每个文件都应推进进度");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn writes_selected_diff_rows_back_to_db() {
        let dir = temp_dir("write-selected");
        let db = dir.join("filehash.db");
        let rows = vec![DiffRow {
            root: String::new(), kind: DiffKind::New,
            rel_path: "a.txt".into(),
            size: Some(3),
            mtime: Some(1.0),
            last_hash_time: Some(2.0),
            sha256: Some("abc".into()),
            note: String::new(),
        }];
        let mut progress = Vec::new();
        let summary = write_selected_with_progress(&db, &rows, "写入全部差异", |done, total| {
            progress.push((done, total));
        })
        .unwrap();
        assert_eq!(progress.first(), Some(&(0, 1)));
        assert_eq!(progress.last(), Some(&(1, 1)));
        assert_eq!(summary.added, 1);
        let records = load_records(&db).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].sha256.as_deref(), Some("abc"));
        let history = read_history(&db, 10).unwrap();
        assert_eq!(history[0].op, "write_scan");
        assert!(history[0].detail.contains("写入全部差异"));
        assert!(history[0].detail.contains("新增 1"));
        assert!(history[0].detail.contains("更新 0"));

        let missing = vec![DiffRow {
            root: String::new(), kind: DiffKind::Missing,
            rel_path: "a.txt".into(),
            size: None,
            mtime: None,
            last_hash_time: None,
            sha256: None,
            note: String::new(),
        }];
        let summary = write_selected(&db, &missing).unwrap();
        assert_eq!(summary.removed, 1);
        assert_eq!(load_records(&db).unwrap()[0].kind, DiffKind::Missing);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn fill_missing_only_touches_hash_and_time() {
        let dir = temp_dir("fill-only");
        fs::write(dir.join("a.txt"), b"abc").unwrap();
        let db = dir.join("filehash.db");
        let quiet = &mut |_: String, _: u8| {};
        run(
            Options {
                source: dir.clone(),
                db: db.clone(),
                mode: Mode::Full,
                recursive: false,
                sample_percent: 0,
                slow: false,
            },
            quiet,
        )
        .unwrap();
        {
            let connection = Connection::open(&db).unwrap();
            connection
                .execute(
                    "UPDATE file_records SET sha256=NULL, file_size=999, mtime=123.5,
                     status='active' WHERE rel_path='a.txt'",
                    [],
                )
                .unwrap();
        }
        let stats = missing_hash_stats(&db).unwrap();
        assert_eq!(stats.count, 1);
        assert_eq!(stats.bytes, 999);
        let summary = fill_missing(&db, &dir, quiet).unwrap();
        assert_eq!(summary.filled, 1);
        let connection = Connection::open(&db).unwrap();
        let (sha, size, mtime, status, last): (String, i64, f64, String, f64) = connection
            .query_row(
                "SELECT sha256, file_size, mtime, status, last_hash_time
                 FROM file_records WHERE rel_path='a.txt'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .unwrap();
        assert_eq!(sha.len(), 64);
        assert_eq!(size, 999);
        assert_eq!(mtime, 123.5);
        assert_eq!(status, "active");
        assert!(last > 0.0);
        assert_eq!(missing_hash_stats(&db).unwrap().count, 0);
        assert!(db_has_prefix(&db, "a.txt").unwrap());
        assert!(!db_has_prefix(&db, "b/").unwrap());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn db_has_prefix_handles_both_separators() {
        let dir = temp_dir("prefix-separator");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::create_dir_all(dir.join("submarine")).unwrap();
        fs::write(dir.join("sub").join("a.txt"), b"a").unwrap();
        fs::write(dir.join("submarine").join("b.txt"), b"b").unwrap();
        let db = dir.join("filehash.db");
        let quiet = &mut |_: String, _: u8| {};
        run(
            Options {
                source: dir.clone(),
                db: db.clone(),
                mode: Mode::Full,
                recursive: true,
                sample_percent: 0,
                slow: false,
            },
            quiet,
        )
        .unwrap();
        // 兼容历史库里用反斜杠保存的 rel_path。
        Connection::open(&db)
            .unwrap()
            .execute(
                "UPDATE file_records SET rel_path='sub\\a.txt'
                 WHERE rel_path='sub/a.txt'",
                [],
            )
            .unwrap();
        assert!(db_has_prefix(&db, "sub/").unwrap());
        assert!(db_has_prefix(&db, "sub\\").unwrap());
        assert!(db_has_prefix(&db, "SUB/").unwrap());
        assert!(!db_has_prefix(&db, "su/").unwrap());
        assert!(!db_has_prefix(&db, "other/").unwrap());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn scan_skips_sqlite_sidecar_files() {
        let dir = temp_dir("sidecar");
        fs::write(dir.join("a.txt"), b"a").unwrap();
        fs::write(dir.join("filehash.db-wal"), b"wal").unwrap();
        fs::write(dir.join("filehash.db-shm"), b"shm").unwrap();
        let db = dir.join("filehash.db");
        let quiet = &mut |_: String, _: u8| {};
        run(
            Options {
                source: dir.clone(),
                db: db.clone(),
                mode: Mode::Full,
                recursive: false,
                sample_percent: 0,
                slow: false,
            },
            quiet,
        )
        .unwrap();
        let records = load_records(&db).unwrap();
        assert!(
            records.iter().all(|row| !row.rel_path.ends_with(".db-wal")
                && !row.rel_path.ends_with(".db-shm")),
            "WAL / SHM 不应进入扫描结果"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn history_records_are_readable_for_managed_db() {
        let dir = temp_dir("history");
        let db = dir.join("filehash.db");
        let connection = Connection::open(&db).unwrap();
        connection.execute_batch(SCHEMA).unwrap();
        drop(connection);
        append_history(&db, "scan", "done", 10, 10, 2, 1, 0, 0, "快速建档").unwrap();
        append_history(&db, "scan", "partial", 10, 8, 1, 0, 0, 2, "完整检查 · 出错").unwrap();
        let rows = read_history(&db, 100).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].status, "partial");
        assert_eq!(rows[1].status, "done");
        let _ = fs::remove_dir_all(dir);
    }
}
