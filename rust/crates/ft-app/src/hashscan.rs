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
//! - `sample`   随机完整检查：只读，从库里按体积均匀抽样重算。

use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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

    fn name(self) -> &'static str {
        match self {
            Mode::Quick => "快速建档",
            Mode::Precheck => "快速预检",
            Mode::Full => "完整建档",
            Mode::Verify => "完整检查",
            Mode::Sample => "随机完整检查",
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
    /// 随机抽查条数（sample 模式）
    pub sample: usize,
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
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs_f64())
        .unwrap_or(0.0)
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
    let file = File::open(path).map_err(|error| format!("{error}"))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = reader.read(&mut buffer).map_err(|error| format!("{error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn rel_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('/', "\\")
}

/// 遍历文件，返回 (rel, abs, size, mtime)。
fn walk(root: &Path, recursive: bool) -> Vec<(String, PathBuf, u64, f64)> {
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
    result.sort_by(|a, b| fsops::natural_cmp(&a.0, &b.0));
    result
}

struct Stored {
    id: i64,
    sha256: Option<String>,
    size: Option<i64>,
    mtime: Option<f64>,
    last: Option<f64>,
    status: String,
}

fn open_db(path: &Path, writable: bool) -> Result<Connection, String> {
    let connection = if writable {
        Connection::open(path)
    } else {
        if !path.is_file() {
            return Err(format!("库不存在：{}", path.display()));
        }
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    }
    .map_err(|error| format!("打开数据库失败：{error}"))?;
    if writable {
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

fn get_stored(connection: &Connection, rel: &str) -> Result<Option<Stored>, String> {
    connection
        .query_row(
            "SELECT id, sha256, file_size, mtime, last_hash_time, status
             FROM file_records WHERE rel_path = ?1",
            params![rel],
            |row| {
                Ok(Stored {
                    id: row.get(0)?,
                    sha256: row.get(1)?,
                    size: row.get(2)?,
                    mtime: row.get(3)?,
                    last: row.get(4)?,
                    status: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                })
            },
        )
        .optional()
        .map_err(|error| format!("查询记录失败：{error}"))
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
                (summary.new + summary.changed + summary.same) as i64,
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

fn fmt_time(seconds: Option<f64>) -> String {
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
    let text = path.to_string_lossy().to_string();
    let stripped = text.strip_prefix(r"\\?\").unwrap_or(&text);
    PathBuf::from(stripped)
}

pub fn plan_merge(root: &Path, _deep: bool) -> Result<MergePlan, String> {
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let root = plain_path(&root);
    if !root.is_dir() {
        return Err(format!("目录不存在：{}", root.display()));
    }
    let own_db = root.join("filehash.db");
    let mut parent: Option<(PathBuf, PathBuf)> = None;
    let mut cursor = root.parent();
    while let Some(dir) = cursor {
        let candidate = dir.join("filehash.db");
        if candidate.is_file() {
            parent = Some((dir.to_path_buf(), candidate));
            break;
        }
        cursor = dir.parent();
    }
    let mut sources: Vec<(String, PathBuf)> = Vec::new();
    if let Some((target_root, target_db)) = parent {
        let base = rel_prefix(&target_root, &root);
        if own_db.is_file() {
            sources.push((base.clone(), own_db.clone()));
        }
        for (rel, path) in sub_dbs(&root, &own_db) {
            let prefix = if base.is_empty() {
                rel
            } else if rel.is_empty() {
                base.clone()
            } else {
                format!("{base}/{rel}")
            };
            sources.push((prefix, path));
        }
        return Ok(MergePlan {
            target_root: plain_path(&target_root),
            target_db,
            sources,
            upward: true,
        });
    }
    Ok(MergePlan {
        target_root: root.clone(),
        target_db: own_db.clone(),
        upward: false,
        sources: sub_dbs(&root, &own_db),
    })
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
    let old_mtime = old_mtime.unwrap_or(0.0);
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
    target
        .execute(
            "UPDATE file_records SET sha256=?1, file_size=?2, mtime=?3, last_hash_time=?4, status=?5
             WHERE id=?6",
            params![new_sha, new_size, mtime, new_last, status, id],
        )
        .map_err(|error| error.to_string())?;
    Ok(2)
}

pub fn merge_dbs(plan: &MergePlan, log: &mut impl FnMut(String, u8)) -> Result<MergeSummary, String> {
    if plan.sources.is_empty() {
        return Err("没有找到可合并的库（本级没有 filehash.db，子目录里也没有）。".into());
    }
    let mut target = Connection::open(&plan.target_db)
        .map_err(|error| format!("打开目标库失败：{error}"))?;
    target
        .execute_batch(SCHEMA)
        .map_err(|error| format!("初始化目标库失败：{error}"))?;
    let target_scan = db_scan_time(&target);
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
        let rows: Vec<(String, Option<String>, Option<i64>, Option<f64>, Option<f64>, Option<String>)> = {
            let mut statement = source
                .prepare(
                    "SELECT rel_path, sha256, file_size, mtime, last_hash_time, status
                     FROM file_records",
                )
                .map_err(|error| error.to_string())?;
            let mapped = statement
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
                .map_err(|error| error.to_string())?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        drop(source);
        let mut local = (0usize, 0usize, 0usize);
        let transaction = target
            .transaction()
            .map_err(|error| format!("开启事务失败：{error}"))?;
        for (rel, sha, size, mtime, last, status) in rows {
            match upsert_row(
                &transaction,
                prefix,
                &rel,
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
        summary.skipped += local.2;
        log(
            format!(
                "  新增 {}｜更新 {}｜跳过 {}",
                local.0, local.1, local.2
            ),
            0,
        );
        // 合并完删除来源库（-wal / -shm / -journal 一起删）
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let path = PathBuf::from(format!("{}{suffix}", source_path.display()));
            let _ = fs::remove_file(path);
        }
        summary.removed += 1;
    }
    let started = now_secs();
    let _ = target.execute(
        "INSERT INTO scan_history(started_at, finished_at, op, status, total, processed, added, updated, removed, failed)
         VALUES(?1, ?2, 'merge', 'ok', ?3, ?4, ?5, ?6, ?7, 0)",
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

    let mut summary = Summary::default();
    if options.mode == Mode::Sample {
        return sample(&connection, &options.source, options.sample.max(1), log);
    }

    let mut files = walk(&options.source, options.recursive);
    // 库文件本身不算扫描对象（它就在源目录里）。
    files.retain(|(_, absolute, _, _)| absolute != &db_path);
    summary.files = files.len();
    if files.is_empty() {
        log("未找到文件。".into(), 0);
        return Ok(summary);
    }
    log(format!("共 {} 个文件，开始比对…", files.len()), 0);

    let mut seen = std::collections::HashSet::new();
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

    for (rel, absolute, size, mtime) in &files {
        seen.insert(rel.to_lowercase());
        let stored = get_stored(&connection, rel)?;
        let Some(row) = stored else {
            // 新增
            let mut digest: Option<String> = None;
            if hashing {
                match sha256_file(absolute) {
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
            if let Some(tx) = transaction.as_ref() {
                let last = if digest.is_some() { Some(now_secs()) } else { None };
                tx.execute(
                    "INSERT OR REPLACE INTO file_records
                     (rel_path, sha256, file_size, mtime, last_hash_time, status)
                     VALUES(?,?,?,?,?,'active')",
                    params![rel, digest, *size as i64, mtime, last],
                )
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
            if pending >= 2000 {
                if let Some(tx) = transaction.take() {
                    tx.commit().map_err(|error| format!("提交失败：{error}"))?;
                }
                transaction = Some(
                    connection
                        .unchecked_transaction()
                        .map_err(|error| format!("开启事务失败：{error}"))?,
                );
                pending = 0;
            }
            continue;
        };

        let same = row.size.map(|value| value as u64) == Some(*size)
            && row
                .mtime
                .map(|value| (value - mtime).abs() < 1e-6)
                .unwrap_or(false);
        if row.status != "active" {
            // 旧版遗留的 deleted 记录：文件又出现 → 恢复
            summary.restored += 1;
            let mut digest = row.sha256.clone();
            if hashing {
                match sha256_file(absolute) {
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
            if let Some(tx) = transaction.as_ref() {
                tx.execute(
                    "UPDATE file_records SET status='active', sha256=?, file_size=?, mtime=?,
                     last_hash_time=? WHERE id=?",
                    params![
                        digest,
                        *size as i64,
                        mtime,
                        if hashing { Some(now_secs()) } else { row.last },
                        row.id
                    ],
                )
                .map_err(|error| format!("写记录失败：{error}"))?;
                pending += 1;
            }
            log(format!("恢复　{rel}"), 0);
            continue;
        }

        if hashing {
            let digest = match sha256_file(absolute) {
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
            if row.sha256.is_none() {
                summary.filled += 1;
                if let Some(tx) = transaction.as_ref() {
                    tx.execute(
                        "UPDATE file_records SET sha256=?, file_size=?, mtime=?, last_hash_time=?
                         WHERE id=?",
                        params![digest, *size as i64, mtime, now_secs(), row.id],
                    )
                    .map_err(|error| format!("写记录失败：{error}"))?;
                    pending += 1;
                }
                log(format!("补哈希　{rel}"), 0);
                continue;
            }
            if row.sha256.as_deref() == Some(digest.as_str()) {
                summary.same += 1;
                if let Some(tx) = transaction.as_ref() {
                    if !same {
                        // 内容一致，只是复制/恢复导致大小或时间变了：静默刷新
                        tx.execute(
                            "UPDATE file_records SET file_size=?, mtime=?, last_hash_time=?
                             WHERE id=?",
                            params![*size as i64, mtime, now_secs(), row.id],
                        )
                        .map_err(|error| format!("写记录失败：{error}"))?;
                        pending += 1;
                    }
                }
                continue;
            }
            summary.changed += 1;
            if let Some(tx) = transaction.as_ref() {
                tx.execute(
                    "UPDATE file_records SET sha256=?, file_size=?, mtime=?, last_hash_time=?
                     WHERE id=?",
                    params![digest, *size as i64, mtime, now_secs(), row.id],
                )
                .map_err(|error| format!("写记录失败：{error}"))?;
                pending += 1;
            }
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
            continue;
        }

        // 不算哈希：size + mtime 判断
        if same {
            summary.same += 1;
            continue;
        }
        summary.changed += 1;
        if let Some(tx) = transaction.as_ref() {
            // 旧哈希已不可信，清空等完整建档补
            tx.execute(
                "UPDATE file_records SET sha256=NULL, file_size=?, mtime=?,
                 last_hash_time=NULL WHERE id=?",
                params![*size as i64, mtime, row.id],
            )
            .map_err(|error| format!("写记录失败：{error}"))?;
            pending += 1;
        }
        log(format!("变更　{rel}（大小或修改时间不同）"), 2);
    }

    // 库里存在、磁盘上已没有的记录
    let mut statement = connection
        .prepare("SELECT id, rel_path FROM file_records WHERE status IS NULL OR status<>'deleted'")
        .map_err(|error| format!("查询库记录失败：{error}"))?;
    let rows = statement
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
        .map_err(|error| format!("读取库记录失败：{error}"))?;
    let mut missing_ids = Vec::new();
    for row in rows.flatten() {
        if !seen.contains(&row.1.to_lowercase()) {
            summary.missing += 1;
            log(format!("缺失　{}", row.1), 2);
            missing_ids.push(row.0);
        }
    }
    drop(statement);
    if writable && !missing_ids.is_empty() {
        if let Some(tx) = transaction.as_ref() {
            for id in &missing_ids {
                tx.execute("DELETE FROM file_records WHERE id=?", params![id])
                    .map_err(|error| format!("删除记录失败：{error}"))?;
            }
            pending += missing_ids.len();
        }
    }

    if let Some(tx) = transaction.take() {
        tx.commit().map_err(|error| format!("提交失败：{error}"))?;
        let _ = pending;
        let _ = record_history(&connection, options.mode, &summary, "done");
    }

    log(
        format!(
            "完成：文件 {} 个｜新增 {}｜变更 {}｜缺失 {}｜补哈希 {}｜一致 {}｜失败 {}",
            summary.files,
            summary.new,
            summary.changed,
            summary.missing,
            summary.filled,
            summary.same,
            summary.errors
        ),
        if summary.errors > 0 { 2 } else { 1 },
    );
    Ok(summary)
}

/// 随机完整检查：从库里已算哈希的记录按文件大小均匀抽样，逐条重算比对。
fn sample(
    connection: &Connection,
    root: &Path,
    count: usize,
    log: &mut impl FnMut(String, u8),
) -> Result<Summary, String> {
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
    let count = count.min(rows.len());
    let step = rows.len() as f64 / count as f64;
    let mut summary = Summary::default();
    log(
        format!(
            "从 {} 条已哈希记录中抽取 {} 条（按体积均匀分布）…",
            rows.len(),
            count
        ),
        0,
    );
    for index in 0..count {
        let position = ((index as f64 + 0.5) * step) as usize;
        let (rel, expected, size) = &rows[position.min(rows.len() - 1)];
        let absolute = root.join(rel.replace('\\', std::path::MAIN_SEPARATOR_STR));
        summary.files += 1;
        match sha256_file(&absolute) {
            Ok(digest) => {
                summary.hashed += 1;
                if &digest == expected {
                    summary.same += 1;
                } else {
                    summary.changed += 1;
                    log(
                        format!(
                            "内容变化　{rel}（{} 字节，{} → {}）",
                            size,
                            short_sha(expected),
                            short_sha(&digest)
                        ),
                        2,
                    );
                }
            }
            Err(error) => {
                summary.errors += 1;
                summary.missing += 1;
                log(format!("读取失败　{rel}：{error}"), 2);
            }
        }
    }
    log(
        format!(
            "抽查完成：{} 条｜一致 {}｜内容变化 {}｜读取失败 {}",
            summary.files, summary.same, summary.changed, summary.errors
        ),
        1,
    );
    Ok(summary)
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
                    sample: 0,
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
                sample: 10,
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
                sample: 10,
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
                sample: 10,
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
                sample: 10,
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
                sample: 10,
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
                sample: 10,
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
                sample: 10,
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
                sample: 20,
            },
            log,
        )
        .unwrap();
        assert!(summary.changed >= 1);
        let _ = fs::remove_dir_all(dir);
    }
}
