#![windows_subsystem = "windows"]

mod archives;
mod cli;
mod changes;
mod duplicates;
mod audio_extract;
mod docs;
mod empty_dirs;
mod encode;
mod ffmpeg;
mod flatten;
mod fsops;
mod grouping;
mod hashscan;
mod image_compress;
mod orientation;
mod rename;
mod rename_tools;
mod rsbackup;
mod robocopy;
mod subtitle_clean;
mod tools;
mod video_merge;

use std::cmp::Ordering as CmpOrdering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use grouping::{GroupMode, Options, SortKey};
use duplicates::{DupFolderData, DupRowData, DupState, FolderSort, KeepRule, ScanOptions, ScanProgress, SortMode, ViewMode};
use rename_tools::{SeqMode, TrimMode, TrimOptions};
use slint::{Model, ModelRc, VecModel};
#[cfg(target_os = "windows")]
use slint::winit_030::{WinitWindowAccessor, winit::event::WindowEvent};

slint::include_modules!();


#[derive(Clone)]
struct HashRootEntry {
    path: PathBuf,
    db: PathBuf,
    enabled: bool,
    checked: bool,
    /// 最近一次扫描时间（0 = 尚未完成过扫描）
    last_scan: f64,
    /// 最近一次扫描模式：快速建档 / 快速预检 / 完整建档 / 完整检查 / 库内抽查
    mode: String,
    /// 配置里缓存的记录数（避免每次开管理窗都全表统计）
    files: usize,
    active: usize,
}

static HASH_ROWS: Mutex<Vec<hashscan::DiffRow>> = Mutex::new(Vec::new());
/// 跨库检索结果单独存放，返回「当前目录」时不破坏原库列表。
static HASH_MULTI_ROWS: Mutex<Vec<hashscan::DiffRow>> = Mutex::new(Vec::new());
static HASH_MULTI_ACTIVE: AtomicBool = AtomicBool::new(false);
static HASH_ROOTS: Mutex<Vec<HashRootEntry>> = Mutex::new(Vec::new());
/// 管理列表里已确认缺库的路径键；只由后台 stat 更新，UI 线程不再逐个 `is_file`。
static HASH_ROOT_MISSING: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
/// 管理列表后台统计的代际号：目录增删后，旧一轮统计不许覆盖新列表。
static HASH_ROOTS_GEN: AtomicU64 = AtomicU64::new(0);
/// 管理列表的当前选区（支持 Ctrl / Shift 多选；首列复选框与选区同步）。
static HASH_ROOT_SELECTION: Mutex<Vec<usize>> = Mutex::new(Vec::new());
static HASH_ROOT_ANCHOR: AtomicI32 = AtomicI32::new(-1);
/// 库概况异步统计的代际号：切了目录之后，旧目录的统计结果不许回写。
static HASH_INFO_GEN: AtomicU64 = AtomicU64::new(0);
/// 跨库搜索的代际号：连续搜索 / 切页后，旧结果不许覆盖新结果。
static HASH_SEARCH_GEN: AtomicU64 = AtomicU64::new(0);
/// 镜像比对的代际号：切换模式 / 交换左右后，旧比对结果不许覆盖新结果。
static HASH_MIRROR_GEN: AtomicU64 = AtomicU64::new(0);
/// 「查看目录」异步载入的代际号：切目录 / 开始扫描后，旧库的读取结果不许回写。
static HASH_VIEW_GEN: AtomicU64 = AtomicU64::new(0);
static HASH_SELECTED: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
/// 硬盘分析：最近一次完整结果，供导出 CSV 使用。
static CHANGE_REPORT: Mutex<Option<changes::ChangeReport>> = Mutex::new(None);
/// 重复文件分析：当前结果与勾选状态。
static DUP_STATE: LazyLock<Mutex<Option<DupState>>> = LazyLock::new(|| Mutex::new(None));
/// 重复文件扫描取消标记：开始新扫描 / 用户停止时置位。
static DUP_SCAN_CANCEL: AtomicBool = AtomicBool::new(false);
/// 重复文件扫描代际号：停止后旧线程结果不能回写。
static DUP_SCAN_GEN: AtomicU64 = AtomicU64::new(0);
/// 按文件夹视图每一行对应的真实目录集合，勾选时按行号取用。
static DUP_FOLDER_TARGETS: LazyLock<Mutex<Vec<Vec<String>>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));
/// 重复分析卡片里的路径输入框内容；输入时只更新这里，避免重建模型打断焦点。
static DUP_EDIT_PATHS: LazyLock<Mutex<Vec<String>>> = LazyLock::new(|| Mutex::new(Vec::new()));
/// 查询代际号：重复点击分析时，旧查询结果不能覆盖新结果。
static CHANGE_GEN: AtomicU64 = AtomicU64::new(0);
/// Shift 连选的锚点（当前页行号）。
static HASH_SELECT_ANCHOR: AtomicI32 = AtomicI32::new(-1);
/// 「写入数据库」弹窗待执行内容：本页差异 / 当前筛选下全部差异。
#[derive(Clone)]
struct HashFilterSnapshot {
    multi: bool,
    search: String,
    search_kind: i32,
    include_missing: bool,
    filter: i32,
}

impl HashFilterSnapshot {
    fn matches(&self, row: &hashscan::DiffRow) -> bool {
        hash_row_matches(
            row,
            &self.search,
            self.search_kind,
            self.include_missing,
            self.filter,
        )
    }
}

/// 哈希扫描页的进程内会话快照。
///
/// 侧栏切页会把共享的 `tool_*` 字段恢复成目标页默认值；扫描线程本身不会停，
/// 但回来时页面已经被当成一次新会话。这里只保存“本次扫描”所需的页面状态，
/// 结果行仍复用全局 `HASH_ROWS`，不复制几十万行数据。
#[derive(Clone)]
struct HashPageState {
    source: String,
    db: String,
    mode: i32,
    sample_percent: i32,
    slow: bool,
    done_sound: bool,
    fill_only: bool,
    running: bool,
    status: String,
    progress: i32,
    progress_text: String,
    summary: String,
    search: String,
    search_kind: i32,
    search_scope: i32,
    include_missing: bool,
    filter: i32,
    page: i32,
    log_expanded: bool,
    /// 跨库检索结果使用另一张全局表；恢复时要同步这个标志，
    /// 否则 `refresh_hash_rows` 会误读当前库的结果。
    multi_active: bool,
    logs: Vec<LogLine>,
}

impl HashPageState {
    fn from_ui(ui: &AppWindow, mut logs: Vec<LogLine>) -> Self {
        if logs.len() > 1000 {
            logs.drain(0..logs.len() - 1000);
        }
        Self {
            source: ui.get_tool_source().to_string(),
            db: ui.get_tool_output().to_string(),
            mode: ui.get_tool_select(),
            sample_percent: ui.get_tool_number(),
            slow: ui.get_hash_slow_scan(),
            done_sound: ui.get_hash_done_sound(),
            fill_only: ui.get_hash_fill_mode(),
            running: ui.get_tool_running(),
            status: ui.get_tool_status().to_string(),
            progress: ui.get_tool_progress(),
            progress_text: ui.get_tool_progress_text().to_string(),
            summary: ui.get_hash_scan_summary().to_string(),
            search: ui.get_hash_search().to_string(),
            search_kind: ui.get_hash_search_kind(),
            search_scope: ui.get_hash_search_scope(),
            include_missing: ui.get_hash_include_missing(),
            filter: ui.get_hash_filter(),
            page: ui.get_hash_page(),
            log_expanded: ui.get_tool_log_expanded(),
            multi_active: HASH_MULTI_ACTIVE.load(Ordering::SeqCst),
            logs,
        }
    }

    /// 只刷新会随扫描进度变化的字段，保留日志环形缓冲。
    /// 模式 / 抽样比例 / 低速 / 补全标记是“本次扫描”的参数：扫描结束后用户
    /// 在页面上临时改它们，不应把旧结果伪装成新参数的结果；下次点开始扫描
    /// 会由 `from_ui` 重新建立会话。
    fn update_from_ui(&mut self, ui: &AppWindow) {
        // 扫描完成/失败的回调可能在别的页面触发；此时 `tool_source` 等共享字段
        // 已经被目标页重置过，绝不能拿来覆盖扫描会话里的扫描根和库路径。
        let on_hash_page = ui.get_current_page() == 20;
        if on_hash_page {
            self.source = ui.get_tool_source().to_string();
            self.db = ui.get_tool_output().to_string();
            self.search = ui.get_hash_search().to_string();
            self.search_kind = ui.get_hash_search_kind();
            self.search_scope = ui.get_hash_search_scope();
            self.include_missing = ui.get_hash_include_missing();
            self.filter = ui.get_hash_filter();
            self.page = ui.get_hash_page();
            self.log_expanded = ui.get_tool_log_expanded();
        }
        self.done_sound = ui.get_hash_done_sound();
        self.running = ui.get_tool_running();
        self.status = ui.get_tool_status().to_string();
        self.progress = ui.get_tool_progress();
        self.progress_text = ui.get_tool_progress_text().to_string();
        self.summary = ui.get_hash_scan_summary().to_string();
        self.multi_active = HASH_MULTI_ACTIVE.load(Ordering::SeqCst);
    }

    /// 只在离开哈希页、通用默认值尚未清空共享字段时调用。
    fn update_view_from_ui(&mut self, ui: &AppWindow) {
        self.source = ui.get_tool_source().to_string();
        self.db = ui.get_tool_output().to_string();
        self.search = ui.get_hash_search().to_string();
        self.search_kind = ui.get_hash_search_kind();
        self.search_scope = ui.get_hash_search_scope();
        self.include_missing = ui.get_hash_include_missing();
        self.filter = ui.get_hash_filter();
        self.page = ui.get_hash_page();
        self.log_expanded = ui.get_tool_log_expanded();
        self.multi_active = HASH_MULTI_ACTIVE.load(Ordering::SeqCst);
    }
}

static HASH_PAGE_STATE: LazyLock<Mutex<Option<HashPageState>>> =
    LazyLock::new(|| Mutex::new(None));

struct HashWriteChoice {
    page_rows: Vec<hashscan::DiffRow>,
    all_rows: Vec<hashscan::DiffRow>,
    /// 未勾选时「写入全部差异」的筛选快照；真正点“全部”时才在后台构造行，
    /// 避免一打开确认框就先在 UI 线程克隆几十万行。
    all_filter: Option<HashFilterSnapshot>,
    all_count: usize,
    db: PathBuf,
    note: &'static str,
}
static HASH_WRITE_CHOICE: LazyLock<Mutex<Option<HashWriteChoice>>> =
    LazyLock::new(|| Mutex::new(None));
/// 当前列表里是否真的有「尚未写回数据库」的扫描差异。
/// 建档类扫描会直接写库，查看数据库也不会产生差异，这两种情况即使
/// 列表上显示过「新增 / 缺失」，也不该再让「写入数据库」弹确认。
static HASH_PENDING_WRITE: AtomicBool = AtomicBool::new(false);
/// 当前列表的来源：0=查看库，1=只读检查结果（可写回），2=改库结果（仅查看）。
static HASH_RESULT_STATE: AtomicI32 = AtomicI32::new(0);
/// 低速扫描的用户选择只在本次进程内保持；软件关闭后回到默认开启。
/// 页面会随导航销毁/重建，不能只依赖 Slint 页面属性的初始值。
static HASH_SLOW_SCAN: AtomicBool = AtomicBool::new(true);
/// 结果表排序：0=原始顺序，1=相对路径，2=大小，3=修改时间，4=上次校验。
static HASH_SORT_COLUMN: AtomicI32 = AtomicI32::new(0);
static HASH_SORT_DESCENDING: AtomicBool = AtomicBool::new(false);
static HASH_ROOTS_LOADED: OnceLock<()> = OnceLock::new();
const HASH_PAGE_SIZE: usize = 500;

/// 离开跨库检索视图：当前库列表仍保存在 HASH_ROWS，不需要重载。
fn clear_hash_multi_view() {
    HASH_MULTI_ACTIVE.store(false, Ordering::SeqCst);
    let old = {
        let mut guard = HASH_MULTI_ROWS.lock().unwrap();
        std::mem::replace(&mut *guard, Vec::new())
    };
    drop_hash_rows_async(old);
}

/// 清空结果表时不要在 UI 线程丢弃整张旧表：查看过百万条记录后再开始扫描，
/// 直接 `Vec::clear()` 会把所有路径字符串析构砸在主线程上，Windows 会标
/// 「未响应」。这里换出空表，老数据量较大时交给后台线程慢慢释放。
fn clear_hash_rows_async() {
    let old = {
        let mut guard = HASH_ROWS.lock().unwrap();
        std::mem::replace(&mut *guard, Vec::new())
    };
    drop_hash_rows_async(old);
}

fn drop_hash_rows_async(old: Vec<hashscan::DiffRow>) {
    if old.len() < 20_000 {
        drop(old);
        return;
    }
    let _ = std::thread::Builder::new()
        .name("hash-row-clear".into())
        .spawn(move || drop(old));
}

/// 扫描/检查/查看库期间产生的哈希日志单独留一份环形缓冲。
/// 共享的 `tool_logs` 会被其它页面重置，不能作为切页恢复的唯一来源。
fn append_hash_session_log(line: LogLine) {
    if let Some(state) = HASH_PAGE_STATE.lock().unwrap().as_mut() {
        state.logs.push(line);
        if state.logs.len() > 1000 {
            state.logs.drain(0..state.logs.len() - 1000);
        }
    }
}

/// 开始一次新的扫描会话：用当前页面状态覆盖旧快照。
fn new_hash_session(ui: &AppWindow) {
    let logs: Vec<LogLine> = ui.get_tool_logs().iter().collect();
    *HASH_PAGE_STATE.lock().unwrap() = Some(HashPageState::from_ui(ui, logs));
}

/// 如果当前还没有会话（例如从“查看目录”的结果直接检查哈希），补一个。
fn ensure_hash_session(ui: &AppWindow) {
    if HASH_PAGE_STATE.lock().unwrap().is_none() {
        new_hash_session(ui);
    }
}

fn update_hash_session_from_ui(ui: &AppWindow) {
    if let Some(state) = HASH_PAGE_STATE.lock().unwrap().as_mut() {
        state.update_from_ui(ui);
    }
}

fn clear_hash_session() {
    *HASH_PAGE_STATE.lock().unwrap() = None;
}

/// 离开哈希页前保存。没有扫描/结果时不创建空会话，避免把一次普通访问
/// 也变成“恢复上次会话”。
fn save_hash_page_state(ui: &AppWindow) {
    let has_result = HASH_RESULT_STATE.load(Ordering::SeqCst) != 0
        || !HASH_ROWS.lock().unwrap().is_empty();
    let mut guard = HASH_PAGE_STATE.lock().unwrap();
    if let Some(state) = guard.as_mut() {
        state.update_from_ui(ui);
        state.update_view_from_ui(ui);
        return;
    }
    if has_result {
        let logs: Vec<LogLine> = ui.get_tool_logs().iter().collect();
        *guard = Some(HashPageState::from_ui(ui, logs));
    }
}

/// 回到哈希页时恢复会话。结果行本身仍在 `HASH_ROWS` / `HASH_MULTI_ROWS`，
/// 这里只恢复页面参数并重新渲染当前页，绝不触发 `load_hash_view_ex` 覆盖结果。
fn restore_hash_page_state(ui: &AppWindow, state: &HashPageState) {
    ui.set_tool_source(state.source.clone().into());
    ui.set_tool_output(state.db.clone().into());
    ui.set_tool_select(state.mode);
    ui.set_tool_number(state.sample_percent);
    HASH_SLOW_SCAN.store(state.slow, Ordering::SeqCst);
    ui.set_hash_slow_scan(state.slow);
    ui.set_hash_done_sound(state.done_sound);
    ui.set_hash_fill_mode(state.fill_only);
    ui.set_tool_running(state.running);
    ui.set_tool_progress(state.progress);
    ui.set_tool_progress_text(state.progress_text.clone().into());
    ui.set_tool_status(state.status.clone().into());
    ui.set_hash_scan_summary(state.summary.clone().into());
    ui.set_hash_search(state.search.clone().into());
    ui.set_hash_search_kind(state.search_kind);
    ui.set_hash_search_scope(state.search_scope);
    ui.set_hash_include_missing(state.include_missing);
    ui.set_hash_filter(state.filter);
    ui.set_hash_page(state.page.max(1));
    ui.set_tool_log_expanded(state.log_expanded);
    ui.set_tool_logs(ModelRc::new(VecModel::from(state.logs.clone())));
    HASH_MULTI_ACTIVE.store(state.multi_active, Ordering::SeqCst);
}

/// 可空数值排序：空值（界面显示「—」）始终排在最后，不随升降序翻到前面。
fn hash_sort_optional<T: PartialOrd>(
    left: Option<T>,
    right: Option<T>,
    descending: bool,
) -> CmpOrdering {
    match (left, right) {
        (Some(left), Some(right)) => {
            let order = left
                .partial_cmp(&right)
                .unwrap_or(CmpOrdering::Equal);
            if descending {
                order.reverse()
            } else {
                order
            }
        }
        (Some(_), None) => CmpOrdering::Less,
        (None, Some(_)) => CmpOrdering::Greater,
        (None, None) => CmpOrdering::Equal,
    }
}

fn hash_sort_compare(
    left: &hashscan::DiffRow,
    right: &hashscan::DiffRow,
    column: i32,
    descending: bool,
) -> CmpOrdering {
    let primary = match column {
        1 => {
            let order = left.rel_path.cmp(&right.rel_path);
            if descending {
                order.reverse()
            } else {
                order
            }
        }
        2 => hash_sort_optional(left.size, right.size, descending),
        3 => hash_sort_optional(left.mtime, right.mtime, descending),
        4 => hash_sort_optional(left.last_hash_time, right.last_hash_time, descending),
        _ => CmpOrdering::Equal,
    };
    primary
        .then_with(|| left.rel_path.cmp(&right.rel_path))
        .then_with(|| left.root.cmp(&right.root))
}

/// 按当前排序状态原地排序；数据装载 / 扫描完成 / 点击表头后都调用这一处。
fn hash_sort_rows(rows: &mut [hashscan::DiffRow]) {
    let column = HASH_SORT_COLUMN.load(Ordering::SeqCst);
    if column <= 0 || rows.len() < 2 {
        return;
    }
    let descending = HASH_SORT_DESCENDING.load(Ordering::SeqCst);
    rows.sort_unstable_by(|left, right| hash_sort_compare(left, right, column, descending));
}

fn request_hash_sort(ui: &AppWindow, column: i32) {
    if !(1..=4).contains(&column) {
        return;
    }
    let previous = HASH_SORT_COLUMN.load(Ordering::SeqCst);
    let descending = if previous == column {
        !HASH_SORT_DESCENDING.load(Ordering::SeqCst)
    } else {
        false
    };
    HASH_SORT_COLUMN.store(column, Ordering::SeqCst);
    HASH_SORT_DESCENDING.store(descending, Ordering::SeqCst);
    ui.set_hash_sort_column(column);
    ui.set_hash_sort_descending(descending);
    {
        let mut rows = HASH_ROWS.lock().unwrap();
        hash_sort_rows(&mut rows);
    }
    {
        let mut rows = HASH_MULTI_ROWS.lock().unwrap();
        hash_sort_rows(&mut rows);
    }
    ui.set_hash_page(1);
    refresh_hash_rows(ui);
}

#[derive(Clone)]
struct MirrorCtx {
    left_root: PathBuf,
    left_db: PathBuf,
    right_root: PathBuf,
    right_db: PathBuf,
    mode: i32,
}

#[derive(Clone)]
enum MirrorSyncScope {
    All,
    Row { left: String, right: String },
    Folder(String),
}

#[derive(Clone)]
struct MirrorSyncOp {
    left_to_right: bool,
    src_rel: String,
    dst_rel: String,
    sha: String,
    size: Option<u64>,
    mtime: Option<f64>,
}

#[derive(Clone)]
struct MirrorSyncPlan {
    context: MirrorCtx,
    ops: Vec<MirrorSyncOp>,
    skipped: usize,
    mode_label: String,
    scope_label: String,
}

#[derive(Clone)]
struct DupViewFile {
    rel: String,
    full: String,
    size: Option<u64>,
    mtime: Option<f64>,
}

#[derive(Clone)]
struct DupViewGroup {
    sha256: String,
    size: Option<u64>,
    files: Vec<DupViewFile>,
}

static HASH_MIRROR_CTX: Mutex<Option<MirrorCtx>> = Mutex::new(None);
static HASH_MIRROR: Mutex<Option<Arc<hashscan::MirrorSummary>>> = Mutex::new(None);
/// 镜像比对树里被收起的目录键（小写相对路径）。
static HASH_MIRROR_COLLAPSED: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
/// 镜像列表当前单选的文件键：`左相对路径|右相对路径`。
static HASH_MIRROR_SELECTED: Mutex<Option<String>> = Mutex::new(None);
static HASH_MIRROR_SYNCING: AtomicBool = AtomicBool::new(false);

fn has_ffmpeg_pair(dir: &Path) -> bool {
    dir.join("ffmpeg.exe").is_file() && dir.join("ffprobe.exe").is_file()
}

fn ffmpeg_ready() -> bool {
    let roots: Vec<PathBuf> = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .map(|dir| vec![dir.clone(), dir.join("bin").join("ffmpeg")])
        .unwrap_or_default();

    if roots.iter().any(|dir| has_ffmpeg_pair(dir)) {
        return true;
    }

    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| has_ffmpeg_pair(&dir)))
        .unwrap_or(false)
}

#[derive(Clone, Copy)]
enum DialogKind { Info = 0, Success = 1, Warning = 2, Error = 3, Confirm = 4 }

#[derive(Clone)]
struct ToolRequest {
    page: usize,
    source: PathBuf,
    output: Option<PathBuf>,
    text: String,
    number: i64,
    check1: bool,
    check2: bool,
    check3: bool,
    check4: bool,
    check5: bool,
    select: i32,
    text2: String,
    /// ⑧ 待处理视频列表（空 = 按 source 扫描）
    files: Vec<PathBuf>,
}

#[derive(Clone)]
struct ResoBackupRequest {
    restore: bool,
    source: PathBuf,
    output: Option<PathBuf>,
    shares: usize,
    threshold: usize,
    password: String,
    encrypt: bool,
    encrypt_filename: bool,
}

/// ⑧ 专用压制请求：文件列表 + 全部界面参数。
#[derive(Clone)]
struct VideoRequest {
    files: Vec<PathBuf>,
    output: Option<PathBuf>,
    mode_index: i64,
    codec_index: i64,
    quality: i64,
    preset: String,
    concurrency: usize,
    burn_subtitles: bool,
    keep_dv: bool,
    move_success: bool,
    move_error: bool,
    move_grown: bool,
    show_console: bool,
    done_sound: bool,
}

struct MergeRun {
    plan: video_merge::Plan,
    options: video_merge::Options,
    key: String,
    param_key: String,
}

enum PendingAction {
    Empty(PathBuf),
    Tool(ToolRequest),
    Rename(rename::Plan),
    /// ⑥⑦ 的改名计划：确认后两阶段执行
    RenameTool(rename_tools::Plan),
    /// ⑦ 列表模式已生成预览，确认后执行
    ItemPlan,
    /// ⑨ 磁盘空间不足时确认后合并
    MergeRun(Box<MergeRun>),
    /// ㉑ 补全哈希：确认后按现有根目录补齐缺失 SHA256
    HashFill,
    /// ㉑ 合并数据库：确认后执行已经算好的合并计划
    HashMerge(Box<hashscan::MergePlan>),
    /// ㉑ 合并数据库：管理目录没找到子库，确认后扫描目标目录再生成计划
    HashMergeScan(PathBuf),
    /// ㉑ 用上级库：管理目录没找到，确认后逐级向上查找 filehash.db
    HashParentScan(PathBuf),
    /// ㉑ 管理扫描目录：确认后只移除配置记录，不动硬盘文件
    HashRootRemove(Vec<String>),
    /// ㉑ 镜像比对：确认后按计划复制文件并回写目标库
    HashMirrorSync(Box<MirrorSyncPlan>),
    /// ㉒ 重复文件：确认后批量移入回收站
    DupRecycle(Vec<PathBuf>),
    /// ㉒ 重复文件：确认后按 (源, 目标) 批量移动
    DupMove(Vec<(PathBuf, PathBuf)>),
    /// ㉑ 检查重复：确认后按 (源, 目标) 移动选中的副本
    HashDupMove(Vec<(PathBuf, PathBuf)>),
    /// ㉑ 检查重复：确认后永久删除
    HashDupDelete(Vec<PathBuf>),
    /// ㉑ 检查重复：确认后移入回收站
    HashDupRecycle(Vec<PathBuf>),
    /// ㉑ 检查重复：确认后把目标文件替换成指向源的硬链接 / 软链接
    HashDupLink {
        hard: bool,
        items: Vec<(PathBuf, PathBuf)>,
    },
}

static UI_HANDLE: OnceLock<Mutex<Option<slint::Weak<AppWindow>>>> = OnceLock::new();
static PENDING_ACTION: OnceLock<Mutex<Option<PendingAction>>> = OnceLock::new();

fn ui_slot() -> &'static Mutex<Option<slint::Weak<AppWindow>>> {
    UI_HANDLE.get_or_init(|| Mutex::new(None))
}

fn pending_slot() -> &'static Mutex<Option<PendingAction>> {
    PENDING_ACTION.get_or_init(|| Mutex::new(None))
}

/// 弹窗正文按字符数预换行：Slint 的 word-wrap 不会拆开长路径/英文串，
/// 直接塞给 Text 会出现右侧溢出；这里提前断行，保证完整可读。
/// 优先在路径分隔符、空格和中文标点处断开，避免把 `ft-merge-parent`
/// 这种目录名从中间劈开。
fn wrap_dialog_message(message: &str, limit: usize) -> String {
    let limit = limit.max(8);
    let mut out = String::with_capacity(message.len() + 16);
    for (line_index, raw_line) in message.split('\n').enumerate() {
        if line_index > 0 {
            out.push('\n');
        }
        let chars: Vec<char> = raw_line.chars().collect();
        let mut start = 0usize;
        while start < chars.len() {
            let remaining = chars.len() - start;
            if remaining <= limit {
                out.extend(chars[start..].iter());
                break;
            }
            let max_end = start + limit;
            let mut break_at = None;
            for index in (start + 1..max_end).rev() {
                let ch = chars[index];
                // 不把 `C:\` 这种盘符前缀单独留在行尾。
                if matches!(ch, '\\' | '/')
                    && index >= 2
                    && chars[index - 1] == ':'
                    && chars[index - 2].is_ascii_alphabetic()
                {
                    continue;
                }
                if matches!(ch, ':' | '：')
                    && index >= 1
                    && chars[index - 1].is_ascii_alphabetic()
                    && chars.get(index + 1) == Some(&'\\')
                {
                    continue;
                }
                if matches!(ch, '\\' | '/' | ' ' | '，' | '。' | '；' | '、' | '：' | ':' | '）' | '】' | ')') {
                    break_at = Some(index + 1);
                    break;
                }
            }
            let break_at = break_at.unwrap_or(max_end);
            let break_at = break_at.max(start + 1);
            out.extend(chars[start..break_at].iter());
            out.push('\n');
            start = break_at;
            while start < chars.len() && chars[start] == ' ' {
                start += 1;
            }
        }
    }
    out
}

fn post_dialog_ex(
    kind: DialogKind,
    title: &str,
    message: &str,
    show_cancel: bool,
    primary: &str,
    cancel: &str,
    show_tertiary: bool,
    tertiary: &str,
    wrap: usize,
) {
    // 任何新弹窗都先作废上一次「写入数据库」的三选一待执行内容，避免误写。
    HASH_WRITE_CHOICE.lock().unwrap().take();
    let Some(weak) = ui_slot().lock().unwrap().clone() else { return; };
    let title = title.to_string();
    let message = wrap_dialog_message(message, wrap.max(12));
    let primary = primary.to_string();
    let cancel = cancel.to_string();
    let tertiary = tertiary.to_string();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_dialog_kind(kind as i32);
            ui.set_dialog_title(title.into());
            ui.set_dialog_message(message.into());
            ui.set_dialog_show_cancel(show_cancel);
            ui.set_dialog_primary_label(primary.into());
            ui.set_dialog_cancel_label(cancel.into());
            ui.set_dialog_show_tertiary(show_tertiary);
            ui.set_dialog_tertiary_label(tertiary.into());
            ui.set_dialog_open(true);
        }
    });
}

fn post_dialog(kind: DialogKind, title: &str, message: &str, show_cancel: bool, primary: &str) {
    post_dialog_ex(kind, title, message, show_cancel, primary, "取消", false, "", 32);
}

fn post_dialog_labels(
    kind: DialogKind,
    title: &str,
    message: &str,
    show_cancel: bool,
    primary: &str,
    cancel: &str,
) {
    post_dialog_ex(kind, title, message, show_cancel, primary, cancel, false, "", 42);
}

fn post_dialog_three(
    kind: DialogKind,
    title: &str,
    message: &str,
    primary: &str,
    cancel: &str,
    tertiary: &str,
) {
    post_dialog_ex(kind, title, message, true, primary, cancel, true, tertiary, 44);
}

fn hide_dialog(ui: &AppWindow) {
    ui.set_dialog_open(false);
}

fn show_error(message: &str) {
    post_dialog(DialogKind::Error, "错误", message, false, "知道了");
}

fn show_info(title: &str, message: &str) {
    post_dialog(DialogKind::Info, title, message, false, "知道了");
}

fn show_warning(message: &str) {
    post_dialog(DialogKind::Warning, "提示", message, false, "知道了");
}

fn show_completion() {
    show_info("完成", "分组结束，详情见日志。");
}

fn request_confirm(message: &str, action: PendingAction) {
    *pending_slot().lock().unwrap() = Some(action);
    post_dialog(DialogKind::Confirm, "确认操作", message, true, "确认执行");
}

/// 带自定义标题的确认框：删除这类高风险动作标题要直接写明后果。
fn request_confirm_with(title: &str, message: &str, action: PendingAction) {
    *pending_slot().lock().unwrap() = Some(action);
    post_dialog_ex(
        DialogKind::Confirm,
        title,
        message,
        true,
        "确认执行",
        "取消",
        false,
        "",
        40,
    );
}

/// 检查重复对话框自带的提示 / 确认卡片。
///
/// 这些弹层不走全局 AppDialog：全屏对话框打开时，全局弹窗的按钮收不到鼠标点击，
/// 而本对话框内部的按钮是正常的，所以确认和结果都在本窗口内画。
static HASH_DUP_NOTICE_ACTION: Mutex<Option<PendingAction>> = Mutex::new(None);

/// kind：0 普通 1 成功 2 警告 3 错误 4 确认
fn hash_dup_notice(
    ui: &AppWindow,
    kind: i32,
    title: &str,
    body: &str,
    primary: &str,
    show_cancel: bool,
    action: Option<PendingAction>,
) {
    *HASH_DUP_NOTICE_ACTION.lock().unwrap() = action;
    ui.set_hash_dup_notice_kind(kind);
    ui.set_hash_dup_notice_title(title.into());
    ui.set_hash_dup_notice_body(wrap_dialog_message(body, 40).into());
    ui.set_hash_dup_notice_primary(primary.into());
    ui.set_hash_dup_notice_cancel(show_cancel);
    ui.set_hash_dup_notice_open(true);
}

fn hide_hash_dup_notice(ui: &AppWindow) {
    ui.set_hash_dup_notice_open(false);
}

/// 取出并清空待执行动作（点「确认执行」时用，必须先取再关卡片）。
fn take_hash_dup_notice_action() -> Option<PendingAction> {
    HASH_DUP_NOTICE_ACTION.lock().unwrap().take()
}

/// 把待执行的批量动作真正跑起来（确认卡片点「确认执行」后调用）。
fn run_hash_dup_action(weak: &slint::Weak<AppWindow>, action: PendingAction) {
    match action {
        PendingAction::HashDupMove(pairs) => execute_hash_dup_move(weak, pairs),
        PendingAction::HashDupDelete(paths) => execute_hash_dup_delete(weak, paths),
        PendingAction::HashDupRecycle(paths) => execute_hash_dup_recycle(weak, paths),
        PendingAction::HashDupLink { hard, items } => execute_hash_dup_link(weak, hard, items),
        _ => {}
    }
}

fn select_rename_source(ui: &AppWindow, path: &Path) {
    ui.set_rename_source(path.to_string_lossy().to_string().into());
    ui.set_rename_status("已选择文件夹，可先预览重命名结果。".into());
}

fn preview_rename(weak: &slint::Weak<AppWindow>, plan_state: &Arc<Mutex<Option<rename::Plan>>>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_rename_running() {
        return;
    }
    let source = rename::clean_path(&ui.get_rename_source());
    if !source.is_dir() {
        show_error("请选择有效的文件夹！");
        return;
    }

    ui.set_rename_running(true);
    ui.set_rename_status("正在扫描文件，请稍候…".into());
    *plan_state.lock().unwrap() = None;

    let recursive = ui.get_rename_recursive();
    let root_name = ui.get_rename_root_name();
    let plan_state = Arc::clone(plan_state);
    let worker = weak.clone();
    std::thread::spawn(move || {
        let result = rename::plan(&source, recursive, root_name);
        let worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = worker.upgrade() else { return; };
            ui.set_rename_running(false);
            match result {
                Ok(plan) => {
                    let count = plan.items.len();
                    let long_count = plan.long_paths.len();
                    let limit = 2000usize;
                    let rows: Vec<RenameRow> = plan
                        .items
                        .iter()
                        .take(limit)
                        .map(|item| RenameRow {
                            old: rename::relative_display(&plan.root, &item.old).into(),
                            new: item
                                .new
                                .file_name()
                                .map(|name| name.to_string_lossy().to_string())
                                .unwrap_or_default()
                                .into(),
                        })
                        .collect();
                    ui.set_rename_old_width(rename_rows_width(&rows, false));
                    ui.set_rename_new_width(rename_rows_width(&rows, true));
                    ui.set_rename_rows(ModelRc::new(VecModel::from(rows)));
                    let time = chrono::Local::now().format("%H:%M:%S").to_string();
                    let mut log_lines: Vec<LogLine> = Vec::new();
                    let message = format!("预览完成：待重命名 {count} 个文件，跳过超长路径 {long_count} 个。");
                    log_lines.push(make_log_line(time.clone().into(), message.into(), 0));
                    for path in plan.long_paths.iter().take(500) {
                        let message = format!("跳过（重命名后超过 255 字符）：{path}");
                        log_lines.push(make_log_line(time.clone().into(), message.into(), 1));
                    }
                    if plan.long_paths.len() > 500 {
                        let message = format!("……其余 {} 条超长路径未展开。", plan.long_paths.len() - 500);
                        log_lines.push(make_log_line(time.clone().into(), message.into(), 1));
                    }
                    ui.set_rename_logs(ModelRc::new(VecModel::from(log_lines)));
                    let mut status = format!("预览完成，待重命名文件：{count} 个；跳过超长路径 {long_count} 个");
                    if count > limit {
                        status.push_str(&format!("；表格仅显示前 {limit} 条"));
                    }
                    ui.set_rename_status(status.into());

                    let mut message = format!("预览完成，待重命名文件：{count} 个");
                    if count > limit {
                        message.push_str(&format!("\n表格仅显示前 {limit} 条，执行时会处理全部文件。"));
                    }
                    if long_count > 0 {
                        message.push_str(&format!(
                            "\n跳过 {long_count} 个文件：重命名后路径超过255字符，Windows无法处理！"
                        ));
                    }
                    *plan_state.lock().unwrap() = if count == 0 { None } else { Some(plan) };
                    show_info("预览结果", &message);
                }
                Err(message) => {
                    ui.set_rename_status("预览失败，请检查路径或权限。".into());
                    show_error(&message);
                }
            }
        });
    });
}

fn request_rename_execution(ui: &AppWindow, plan_state: &Arc<Mutex<Option<rename::Plan>>>) {
    if ui.get_rename_running() {
        return;
    }
    let Some(plan) = plan_state.lock().unwrap().take() else {
        show_warning("请先点击【预览重命名结果】！");
        return;
    };
    request_confirm(
        "确认执行重命名？操作前务必备份文件！\n一旦重命名无法自动恢复！",
        PendingAction::Rename(plan),
    );
}

fn execute_rename_plan(weak: &slint::Weak<AppWindow>, plan: rename::Plan) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_rename_running() {
        return;
    }
    ui.set_rename_running(true);
    ui.set_rename_status("正在执行重命名，请稍候…".into());
    let worker = weak.clone();
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let mut log_lines: Vec<(String, String)> = Vec::new();
        let now = || chrono::Local::now().format("%H:%M:%S").to_string();
        log_lines.push((
            now(),
            format!("开始执行重命名：{} 项", plan.items.len()),
        ));
        let (success, failed, errors) = rename::apply(&plan, |message| {
            log_lines.push((now(), message.to_string()));
        });
        log_lines.push((
            now(),
            format!(
                "执行完成：成功 {success} 个，失败 {failed} 个，耗时 {:.2} 秒",
                started.elapsed().as_secs_f64()
            ),
        ));
        let mut message = format!("成功:{success} 个，失败:{failed} 个");
        if !errors.is_empty() {
            message.push_str("\n\n");
            message.push_str(&errors.into_iter().take(20).collect::<Vec<_>>().join("\n"));
        }
        let worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker.upgrade() {
                ui.set_rename_running(false);
                ui.set_rename_status(format!("执行完成：成功 {success} 个，失败 {failed} 个").into());
                ui.set_rename_rows(ModelRc::new(VecModel::from(Vec::<RenameRow>::new())));
                ui.set_rename_old_width(0.0);
                ui.set_rename_new_width(0.0);
                let lines: Vec<LogLine> = log_lines
                    .into_iter()
                    .map(|(time, message)| {
                        let level = if message.starts_with("失败") { 2 } else { 0 };
                        make_log_line(time.into(), message.into(), level)
                    })
                    .collect();
                ui.set_rename_logs(ModelRc::new(VecModel::from(lines)));
                ui.set_rename_log_expanded(true);
                show_info("执行完成", &message);
            }
        });
    });
}
fn current_dir_from(raw: &str) -> Option<PathBuf> {
    let text = raw.trim().trim_matches('"').trim_matches('\'');
    if text.is_empty() {
        return None;
    }
    let path = PathBuf::from(text.replace('/', "\\"));
    path.is_dir().then_some(path)
}

fn start_flatten(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    if ui.get_flatten_running() {
        return;
    }
    let Some(source) = current_dir_from(&ui.get_flatten_source()) else {
        show_error("请填写有效的根目录！");
        return;
    };
    ui.set_flatten_source(source.to_string_lossy().to_string().into());
    ui.set_flatten_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    ui.set_flatten_running(true);
    ui.set_flatten_status("正在移动，请稍候…".into());

    let recursive = ui.get_flatten_recursive();
    let rename_on_conflict = ui.get_flatten_rename();
    let delete_empty = ui.get_flatten_delete();
    let start_note = format!(
        "开始移动：源={} 递归={} 重名自动改名={} 删除空文件夹={}",
        source.display(),
        recursive,
        rename_on_conflict,
        delete_empty
    );
    let worker = weak.clone();
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        push_flatten_log(&worker, start_note, 0);
        let logger = worker.clone();
        let mut log = move |message: String| push_flatten_log(&logger, message, 0);
        let result = flatten::run(
            &source,
            recursive,
            delete_empty,
            rename_on_conflict,
            &mut log,
        );
        let mut completion = String::new();
        let (status, succeeded) = match &result {
            Ok(summary) => {
                completion = flatten::completion_text(summary);
                (
                    format!(
                        "完成：成功 {} 个，重名改名 {} 个，跳过同名 {} 个，失败 {} 个，删除空文件夹 {} 个",
                        summary.moved, summary.renamed, summary.skipped, summary.failed, summary.removed_dirs
                    ),
                    true,
                )
            }
            Err(message) => {
                push_flatten_log(&worker, format!("移动失败：{message}"), 2);
                (format!("移动失败：{message}"), false)
            }
        };
        push_flatten_log(
            &worker,
            format!(
                "移动结束：耗时 {:.2} 秒；结果：{status}",
                started.elapsed().as_secs_f64()
            ),
            if succeeded { 0 } else { 2 },
        );
        let worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker.upgrade() {
                ui.set_flatten_status(status.into());
                ui.set_flatten_running(false);
                if succeeded {
                    show_info("完成", &completion);
                }
            }
        });
    });
}

fn start_empty(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    if ui.get_empty_running() {
        return;
    }
    let Some(source) = current_dir_from(&ui.get_empty_source()) else {
        show_error("请填写有效的目标目录！");
        return;
    };
    request_confirm(
        &format!(
            "将删除【{}】下所有空文件夹（含嵌套空目录，根目录本身保留）。\n确认继续？",
            source.display()
        ),
        PendingAction::Empty(source),
    );
}

fn begin_empty(weak: &slint::Weak<AppWindow>, source: PathBuf) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_empty_running() {
        return;
    }
    ui.set_empty_source(source.to_string_lossy().to_string().into());
    ui.set_empty_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    ui.set_empty_running(true);
    ui.set_empty_status("正在清理，请稍候…".into());

    let worker = weak.clone();
    let start_note = format!("开始清理空文件夹：目标={}", source.display());
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        push_empty_log(&worker, start_note, 0);
        let logger = worker.clone();
        let mut log = move |message: String| push_empty_log(&logger, message, 0);
        let result = empty_dirs::remove_empty_loop(&source, &mut log);
        let (status, succeeded, completion) = match &result {
            Ok((rounds, deleted)) => (
                format!("完成：删除 {deleted} 个空文件夹"),
                true,
                empty_dirs::completion_text(*rounds, *deleted),
            ),
            Err(message) => {
                push_empty_log(&worker, format!("清理失败：{message}"), 2);
                (format!("清理失败：{message}"), false, String::new())
            }
        };
        push_empty_log(
            &worker,
            format!(
                "清理结束：耗时 {:.2} 秒；结果：{status}",
                started.elapsed().as_secs_f64()
            ),
            if succeeded { 0 } else { 2 },
        );
        let worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker.upgrade() {
                ui.set_empty_status(status.into());
                ui.set_empty_running(false);
                if succeeded {
                    show_info("完成", &completion);
                }
            }
        });
    });
}
fn raw_path(raw: &str) -> Option<PathBuf> {
    let cleaned = grouping::clean_value(raw);
    if cleaned.is_empty() {
        return None;
    }
    Some(PathBuf::from(cleaned.replace('/', "\\")))
}

// ---------------------------------------------------------------------------
// ⑳ 硬盘哈希扫描：页面状态、结果表筛选、管理扫描目录
// ---------------------------------------------------------------------------

/// Rust 版所有配置文件统一放在这一个固定目录（窗口状态、管理目录列表都在此）。
fn hash_config_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("FileToolbox-Rust")
}

fn hash_root_config_path() -> PathBuf {
    hash_config_dir().join("hashscan_roots.tsv")
}

/// Windows 路径比较键：统一斜杠、去尾部斜杠、忽略大小写。
fn hash_path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .to_lowercase()
        .trim_end_matches('\\')
        .to_string()
}

/// 路径比较键的“物理形态”：映射盘 `U:\...` 和 `\\server\share\...`
/// 字符串不同但实际是同一目录，管理目录查找时必须能对上。
fn hash_canonical_path_key(path: &Path) -> String {
    let normalized =
        hash_plain_path(&fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
    hash_path_key(&normalized)
}

fn load_hash_roots() {
    if HASH_ROOTS_LOADED.get().is_some() {
        return;
    }
    if let Ok(text) = std::fs::read_to_string(hash_root_config_path()) {
        let mut repaired = false;
        let mut roots = HASH_ROOTS.lock().unwrap();
        for line in text.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 2 || parts[0].trim().is_empty() {
                continue;
            }
            let raw_path = PathBuf::from(parts[0]);
            let raw_db = PathBuf::from(parts[1]);
            let path = hash_repair_stored_path(&raw_path);
            let db = hash_repair_stored_path(&raw_db);
            if path != raw_path || db != raw_db {
                repaired = true;
            }
            roots.push(HashRootEntry {
                path,
                db,
                enabled: parts.get(2).map(|value| *value != "0").unwrap_or(true),
                checked: parts.get(3).map(|value| *value == "1").unwrap_or(false),
                last_scan: parts.get(4).and_then(|value| value.parse().ok()).unwrap_or(0.0),
                mode: parts.get(5).copied().unwrap_or_default().to_string(),
                files: parts.get(6).and_then(|value| value.parse().ok()).unwrap_or(0),
                active: parts.get(7).and_then(|value| value.parse().ok()).unwrap_or(0),
            });
        }
        drop(roots);
        if repaired {
            // 旧版本写下的 `UNC\...` 只修内存不够，下一次启动还会读回坏路径；
            // 这里顺手写回，之后的查找、合并和上级库匹配才稳定。
            save_hash_roots();
        }
    }
    let _ = HASH_ROOTS_LOADED.set(());
}

fn save_hash_roots() {
    let roots = HASH_ROOTS.lock().unwrap();
    let text = roots
        .iter()
        .map(|root| {
            format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                root.path.display(),
                root.db.display(),
                u8::from(root.enabled),
                u8::from(root.checked),
                root.last_scan,
                root.mode,
                root.files,
                root.active
            )
        })
        .collect::<Vec<_>>()
        .join("\r\n");
    let path = hash_root_config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, text);
}

// 结果表列宽单独存一份 JSON；窗口状态仍由 window.json 管理，互不影响。
// 列宽单位是 Slint 逻辑像素，跟随系统缩放，不存物理像素。
const HASH_COL_MIN_WIDTH: f32 = 30.0;
const HASH_COL_MAX_WIDTH: f32 = 2000.0;

#[derive(Clone, Copy)]
struct HashColumnWidths {
    check: f32,
    root: f32,
    path: f32,
    size: f32,
    mtime: f32,
    last: f32,
    sha: f32,
    status: f32,
}

impl Default for HashColumnWidths {
    fn default() -> Self {
        Self {
            check: 30.0,
            root: 108.0,
            path: 200.0,
            size: 54.0,
            mtime: 224.0,
            last: 224.0,
            sha: 80.0,
            status: 170.0,
        }
    }
}

fn hash_columns_path() -> PathBuf {
    hash_config_dir().join("hash_columns.json")
}

fn hash_col_width(value: Option<&serde_json::Value>, fallback: f32) -> f32 {
    value
        .and_then(|item| item.as_f64())
        .map(|item| item as f32)
        .unwrap_or(fallback)
        .clamp(HASH_COL_MIN_WIDTH, HASH_COL_MAX_WIDTH)
}

fn load_hash_column_widths() -> HashColumnWidths {
    let defaults = HashColumnWidths::default();
    let Ok(text) = std::fs::read_to_string(hash_columns_path()) else {
        return defaults;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return defaults;
    };
    HashColumnWidths {
        check: hash_col_width(value.get("check"), defaults.check),
        root: hash_col_width(value.get("root"), defaults.root),
        path: hash_col_width(value.get("path"), defaults.path),
        size: hash_col_width(value.get("size"), defaults.size),
        mtime: hash_col_width(value.get("mtime"), defaults.mtime),
        last: hash_col_width(value.get("last"), defaults.last),
        sha: hash_col_width(value.get("sha"), defaults.sha),
        status: hash_col_width(value.get("status"), defaults.status),
    }
}

fn restore_hash_column_widths(ui: &AppWindow) {
    let widths = load_hash_column_widths();
    ui.set_hash_col_check(widths.check);
    ui.set_hash_col_root(widths.root);
    ui.set_hash_col_path(widths.path);
    ui.set_hash_col_size(widths.size);
    ui.set_hash_col_mtime(widths.mtime);
    ui.set_hash_col_last(widths.last);
    ui.set_hash_col_sha(widths.sha);
    ui.set_hash_col_status(widths.status);
}

fn save_hash_column_widths(ui: &AppWindow) {
    let path = hash_columns_path();
    let clamp = |value: f32| value.clamp(HASH_COL_MIN_WIDTH, HASH_COL_MAX_WIDTH);
    let value = serde_json::json!({
        "version": 1,
        "check": clamp(ui.get_hash_col_check()),
        "root": clamp(ui.get_hash_col_root()),
        "path": clamp(ui.get_hash_col_path()),
        "size": clamp(ui.get_hash_col_size()),
        "mtime": clamp(ui.get_hash_col_mtime()),
        "last": clamp(ui.get_hash_col_last()),
        "sha": clamp(ui.get_hash_col_sha()),
        "status": clamp(ui.get_hash_col_status()),
    });
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, value.to_string());
}

/// 扫描开始 / 结束后登记扫描根目录：重复路径移到列表最前，统计与模式一起刷新。
/// 只读预检没有生成库文件时也登记，管理弹窗里会标成「缺库」；这样任何扫描过的
/// 目录都能在「管理扫描目录」里找到，后续再建库或重新启用即可。
fn upsert_hash_root(root: &Path, db: &Path, mode: Option<&str>, touch_last: bool) {
    load_hash_roots();
    let info = hashscan::db_info(db);
    let key = hash_path_key(root);
    let canonical_key = hash_canonical_path_key(root);
    let same_root = |item: &HashRootEntry| {
        hash_path_key(&item.path) == key || hash_canonical_path_key(&item.path) == canonical_key
    };
    let mut roots = HASH_ROOTS.lock().unwrap();
    let previous = roots.iter().find(|item| same_root(item)).cloned();
    if let Some(position) = roots.iter().position(|item| same_root(item)) {
        roots.remove(position);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    roots.insert(
        0,
        HashRootEntry {
            path: root.to_path_buf(),
            db: db.to_path_buf(),
            enabled: previous.as_ref().map(|item| item.enabled).unwrap_or(true),
            checked: previous.as_ref().map(|item| item.checked).unwrap_or(false),
            last_scan: if touch_last {
                now
            } else {
                previous.as_ref().map(|item| item.last_scan).unwrap_or(info.last_scan)
            },
            mode: mode
                .map(str::to_string)
                .or_else(|| previous.map(|item| item.mode))
                .unwrap_or_default(),
            files: info.records,
            active: info.active,
        },
    );
    drop(roots);
    save_hash_roots();
}

/// 当前库是否已在「管理扫描目录」里登记（含根目录包含该库的情形）。
fn registered_hash_root<'a>(db: &Path, roots: &'a [HashRootEntry]) -> Option<&'a HashRootEntry> {
    let key = hash_path_key(db);
    roots.iter().find(|item| {
        let db_key = hash_path_key(&item.db);
        let root_key = hash_path_key(&item.path);
        key == db_key
            || key == root_key
            || (!root_key.is_empty() && key.starts_with(&format!("{root_key}\\")))
    })
}

/// 找当前目录的上级库：先看已管理目录（不遍历文件夹），再看文件系统。
/// 只用于状态提示，不修改当前扫描根目录。
fn find_parent_hash_db_for_info(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let roots = HASH_ROOTS.lock().unwrap().clone();
    let mut best: Option<(usize, PathBuf, PathBuf)> = None;
    for item in roots.iter().filter(|item| item.db.is_file()) {
        if let Some(parent) = root
            .ancestors()
            .skip(1)
            .find(|candidate| hash_path_key(candidate) == hash_path_key(&item.path))
        {
            let depth = parent.components().count();
            if best.as_ref().map_or(true, |value| depth > value.0) {
                best = Some((depth, parent.to_path_buf(), item.db.clone()));
            }
        }
    }
    if let Some((_, parent, db)) = best {
        return Some((parent, db));
    }
    for parent in root.ancestors().skip(1) {
        let db = parent.join("filehash.db");
        if db.is_file() {
            return Some((parent.to_path_buf(), db));
        }
    }
    None
}

/// 当前扫描根目录对应的数据库：优先根目录下的 filehash.db；
/// 没有时回退到「管理扫描目录」里为该根目录登记过的库；再没有就是待新建的
/// `<根目录>\filehash.db`。不再接受手工填写的库路径。
fn hash_db_path(source: &Path) -> PathBuf {
    if source.as_os_str().is_empty() {
        return PathBuf::new();
    }
    // 允许把 .db 文件直接拖进扫描根目录输入框，此时当前库就是该文件。
    // 这里用扩展名判断，避免在网络盘上先做一次 is_file 卡住。
    if source
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("db"))
    {
        return source.to_path_buf();
    }
    // 已登记的根目录优先按路径匹配，且不逐个 stat 库文件：网络盘 / 断开的
    // 映射盘上一次 is_file 就可能卡几秒，而这一步常在 UI 线程执行。
    load_hash_roots();
    let roots = HASH_ROOTS.lock().unwrap();
    if let Some(entry) = roots
        .iter()
        .find(|item| hash_path_key(&item.path) == hash_path_key(source))
    {
        return entry.db.clone();
    }
    let natural = source.join("filehash.db");
    if natural.is_file() {
        return natural;
    }
    // 同一目录可能以映射盘（U:\...）登记，但当前输入已被 canonicalize 成
    // UNC（\\server\share\...）；字符串比较失败时再按物理路径对一次。
    let canonical_key = hash_canonical_path_key(source);
    if let Some(entry) = roots
        .iter()
        .find(|item| hash_canonical_path_key(&item.path) == canonical_key)
    {
        return entry.db.clone();
    }
    natural
}

fn hash_size_text(bytes: u64) -> String {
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

fn hash_size_text_2(bytes: u64) -> String {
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
        format!("{value:.2} {}", UNITS[unit])
    }
}

/// 当前数据库那一行摘要：库内容 + 更新时间 + 扫描根目录。
/// 必须与「开始扫描」实际使用的库一致，避免切了目录还以为在写原来的库。
fn hash_info_text(db: &Path, root: Option<&Path>) -> String {
    let root_text = root
        .filter(|path| !path.as_os_str().is_empty())
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "—".into());
    if !db.is_file() {
        return format!("尚无数据库 · 扫描根目录：{root_text}");
    }
    let info = hashscan::db_info(db);
    let updated = if info.last_scan > 0.0 {
        let relative = hash_relative_short(info.last_scan);
        if relative == "刚刚" {
            "刚刚更新".to_string()
        } else {
            format!("{relative}前更新")
        }
    } else {
        "尚未扫描".to_string()
    };
    format!(
        "库内 {} 条 · 未算 {} 条 · {} · 扫描根目录：{}",
        info.records, info.unhashed, updated, root_text
    )
}

fn hash_history_op_name(op: &str) -> String {
    match op {
        "scan" => "扫描建档",
        "fill" => "补齐哈希",
        "merge" => "合并数据库",
        "write_scan" => "写入数据库",
        "verify" => "检查",
        other => other,
    }
    .to_string()
}

/// 状态 → 界面文案 / 颜色档位（0 完成、1 未完成或部分、2 失败）。
fn hash_history_status(status: &str) -> (String, i32) {
    match status {
        "done" | "ok" => ("完成".to_string(), 0),
        "aborted" => ("未完成".to_string(), 1),
        "cancelled" => ("已停止".to_string(), 1),
        "partial" => ("部分完成".to_string(), 1),
        "error" => ("失败".to_string(), 2),
        other => (other.to_string(), 2),
    }
}

/// 切换扫描根目录：数据库、旧结果和勾选都不能留着，否则表里的行会张冠李戴。
/// 数据库跟随根目录自动定位，不再保留手工填写的库路径。
fn hash_source_changed(ui: &AppWindow) {
    // 换扫描根目录就是换一次业务会话；旧结果不能再叫“本次扫描”。
    // 扫描运行中输入框本身是禁用的，这里再兜一层，避免后台任务被误清。
    if !ui.get_tool_running() {
        clear_hash_session();
    }
    let source = raw_path(&ui.get_tool_source().to_string());
    let db = source.as_deref().map(hash_db_path).unwrap_or_default();
    ui.set_tool_output(
        if db.as_os_str().is_empty() {
            "".into()
        } else {
            db.to_string_lossy().to_string().into()
        },
    );
    ui.set_hash_page(1);
    ui.set_hash_scan_summary("".into());
    HASH_SELECTED.lock().unwrap().clear();
    clear_hash_rows_async();
    HASH_PENDING_WRITE.store(false, Ordering::SeqCst);
    HASH_RESULT_STATE.store(0, Ordering::SeqCst);
    ui.set_hash_rows_writable(false);
    refresh_hash_rows(ui);
    schedule_hash_info(&ui.as_weak());
    ui.set_tool_status(
        source
            .map(|_| "已选择扫描目录".to_string())
            .unwrap_or_else(|| "请填写有效的扫描根目录".to_string())
            .into(),
    );
}

/// 后台统计库概况：整表聚合不放主线程；代际号 + 路径复核防止旧结果盖掉新目录。
fn schedule_hash_info(weak: &slint::Weak<AppWindow>) {
    let generation = HASH_INFO_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let Some(ui) = weak.upgrade() else { return; };
    ui.set_hash_root_config(hash_root_config_path().to_string_lossy().to_string().into());
    let source = raw_path(&ui.get_tool_source().to_string()).unwrap_or_default();
    ui.set_hash_db_info("库内统计读取中…".into());
    let weak = weak.clone();
    // 路径解析、is_file、整表聚合全部放到后台：网络目录 / 断开的映射盘
    // 上任何一次同步 stat 都可能把主线程卡过 5 秒，Windows 就会标「未响应」。
    std::thread::spawn(move || {
        let db = hash_db_path(&source);
        let output = if db.as_os_str().is_empty() {
            String::new()
        } else {
            db.to_string_lossy().to_string()
        };
        let text = hash_info_text(&db, Some(&source));
        let source_key = hash_path_key(&source);
        let _ = slint::invoke_from_event_loop(move || {
            if generation != HASH_INFO_GEN.load(Ordering::SeqCst) {
                return;
            }
            let Some(ui) = weak.upgrade() else { return; };
            let current_source = raw_path(&ui.get_tool_source().to_string()).unwrap_or_default();
            if hash_path_key(&current_source) != source_key {
                return;
            }
            ui.set_tool_output(output.into());
            ui.set_hash_db_info(text.into());
        });
    });
}

fn hash_row_model(row: &hashscan::DiffRow, selected: &HashSet<String>) -> HashRow {
    HashRow {
        checked: selected.contains(&row.rel_path.to_lowercase()),
        rel: row.rel_path.clone().into(),
        root: row.root.clone().into(),
        size: row
            .size
            .map(hash_size_text)
            .unwrap_or_else(|| "—".into())
            .into(),
        mtime: row
            .mtime
            .map(hash_relative_time)
            .unwrap_or_else(|| "—".into())
            .into(),
        last: row
            .last_hash_time
            .map(hash_relative_time)
            .unwrap_or_else(|| "—".into())
            .into(),
        sha: row
            .sha256
            .as_deref()
            .map(|value| value.chars().take(12).collect::<String>())
            .unwrap_or_else(|| "—".into())
            .into(),
        // 变更与补哈希都带原因：前者可能只是大小/时间变了，后者要说明
        // 是「库内缺哈希、已补算」而不是文件内容变了。
        status: if matches!(
            row.kind,
            hashscan::DiffKind::Changed | hashscan::DiffKind::Filled
        ) && !row.note.trim().is_empty()
        {
            format!("{} · {}", row.kind.label(), row.note.trim()).into()
        } else {
            row.kind.label().into()
        },
        kind: row.kind.code(),
    }
}

/// 按当前搜索 / 筛选 / 分页刷新底部结果表。
fn refresh_hash_rows(ui: &AppWindow) {
    let multi = HASH_MULTI_ACTIVE.load(Ordering::SeqCst);
    // 不要克隆整张结果表：整盘扫描可能有几十万条，克隆一次就能把 UI 卡住
    // 好几秒。这里只持锁读取，真正生成 Slint 行的只有当前页 500 条。
    let rows_guard = if multi {
        HASH_MULTI_ROWS.lock().unwrap()
    } else {
        HASH_ROWS.lock().unwrap()
    };
    let rows: &[hashscan::DiffRow] = &rows_guard;
    let search = ui.get_hash_search().to_string().to_lowercase();
    let search_kind = ui.get_hash_search_kind();
    let include_missing = ui.get_hash_include_missing();
    let filter = ui.get_hash_filter();
    let selected = HASH_SELECTED.lock().unwrap().clone();

    let matches_search = |row: &hashscan::DiffRow| -> bool {
        if search.is_empty() {
            return true;
        }
        if search_kind == 1 {
            row.sha256
                .as_deref()
                .map(|value| value.to_lowercase().starts_with(&search))
                .unwrap_or(false)
        } else {
            row.rel_path.to_lowercase().contains(&search)
        }
    };
    let matches_filter = |row: &hashscan::DiffRow| -> bool {
        match filter {
            1 => matches!(
                row.kind,
                hashscan::DiffKind::New | hashscan::DiffKind::Restored
            ),
            2 => row.kind == hashscan::DiffKind::Changed,
            3 => row.kind == hashscan::DiffKind::Missing,
            // 4 = 补哈希：库内原本缺 SHA256，本次只是补算，文件本身没变，
            // 不能混进「变更」。与 5/6 的已计算/未计算是正交维度。
            4 => row.kind == hashscan::DiffKind::Filled,
            5 => row
                .sha256
                .as_deref()
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false),
            6 => !row
                .sha256
                .as_deref()
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false),
            _ => true,
        }
    };

    // 分组计数按 Python 版口径：先应用「含缺失」和搜索条件，再统计各分类。
    // 「已计算 / 未计算」是正交维度（按 SHA256 是否已有值），会和新增/更新/删除同时计数。
    // 「补哈希」单独一类：只代表库内缺哈希被补算，文件内容/大小/时间都没变。
    // 以前这里先 collect 一份 base、再分别过滤 5 次；百万条结果时等于在 UI
    // 线程走 6~7 遍全表。现在只统计一遍，第二遍只取当前页 500 行。
    let mut all_count = 0usize;
    let mut new_count = 0usize;
    let mut changed_count = 0usize;
    let mut filled_count = 0usize;
    let mut missing_count = 0usize;
    let mut computed_count = 0usize;
    let mut filtered_total = 0usize;
    let mut pending_total = 0usize;
    for row in rows {
        if row.kind != hashscan::DiffKind::Same {
            pending_total += 1;
        }
        if !include_missing && row.kind == hashscan::DiffKind::Missing {
            continue;
        }
        if !matches_search(row) {
            continue;
        }
        all_count += 1;
        match row.kind {
            hashscan::DiffKind::New | hashscan::DiffKind::Restored => new_count += 1,
            hashscan::DiffKind::Changed => changed_count += 1,
            hashscan::DiffKind::Filled => filled_count += 1,
            hashscan::DiffKind::Missing => missing_count += 1,
            _ => {}
        }
        if row
            .sha256
            .as_deref()
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
        {
            computed_count += 1;
        }
        if matches_filter(row) {
            filtered_total += 1;
        }
    }
    let uncomputed_count = all_count.saturating_sub(computed_count);
    let state = HASH_RESULT_STATE.load(Ordering::SeqCst);
    let has_pending = !multi && state == 1 && pending_total > 0;
    HASH_PENDING_WRITE.store(has_pending, Ordering::SeqCst);
    ui.set_hash_all_count(all_count as i32);
    ui.set_hash_new_count(new_count as i32);
    ui.set_hash_changed_count(changed_count as i32);
    ui.set_hash_filled_count(filled_count as i32);
    ui.set_hash_missing_count(missing_count as i32);
    ui.set_hash_computed_count(computed_count as i32);
    ui.set_hash_uncomputed_count(uncomputed_count as i32);
    ui.set_hash_has_pending(has_pending);
    ui.set_hash_multi_view(multi);
    ui.set_hash_rows_writable(state == 1 && !multi);
    // 查看库（state 0）也要允许勾选，才能右键「检查哈希」并多选；
    // 建档结果（state 2）已经直接写库，保持只读；跨库结果整体只读。
    ui.set_hash_selectable(state != 2 && !multi);
    ui.set_hash_selected_count(selected.len() as i32);
    ui.set_hash_list_summary(
        if multi {
            format!("跨库 {all_count} 条（只读）")
        } else {
            match state {
                0 => format!("库内 {all_count} 条"),
                1 if all_count == 0 => "本次没有差异".to_string(),
                1 => format!("差异 {all_count} 条（未写库）"),
                _ if all_count == 0 => "本次没有差异".to_string(),
                _ => format!("本次差异 {all_count} 条（已改库，仅查看）"),
            }
        }
        .into(),
    );

    let pages = filtered_total.div_ceil(HASH_PAGE_SIZE).max(1);
    let page = ui.get_hash_page().clamp(1, pages as i32);
    let start = (page as usize - 1) * HASH_PAGE_SIZE;
    let end = (start + HASH_PAGE_SIZE).min(filtered_total);
    let mut model: Vec<HashRow> = Vec::with_capacity(HASH_PAGE_SIZE.min(end.saturating_sub(start)));
    if filtered_total > 0 {
        let mut seen = 0usize;
        for row in rows {
            if !include_missing && row.kind == hashscan::DiffKind::Missing {
                continue;
            }
            if !matches_search(row) || !matches_filter(row) {
                continue;
            }
            if seen >= start && model.len() < HASH_PAGE_SIZE {
                model.push(hash_row_model(row, &selected));
            }
            seen += 1;
            if seen >= end {
                break;
            }
        }
    }

    ui.set_hash_rows(ModelRc::new(VecModel::from(model)));
    ui.set_hash_total(filtered_total as i32);
    ui.set_hash_page(page);
    ui.set_hash_pages(pages as i32);
    ui.set_hash_range_text(
        if filtered_total == 0 {
            "共 0 条".to_string()
        } else {
            format!("共 {filtered_total} 条")
        }
        .into(),
    );
}

/// 执行搜索按钮：范围为「所有管理目录」时跨库只读检索，否则退回当前列表过滤。
fn run_hash_search(ui: &AppWindow) {
    let scope = ui.get_hash_search_scope();
    let state = HASH_RESULT_STATE.load(Ordering::SeqCst);
    let keyword = ui.get_hash_search().to_string();
    let by_sha = ui.get_hash_search_kind() == 1;
    hash_trace(
        ui,
        0,
        format!(
            "[操作] 搜索｜关键字={:?}｜类型={}｜范围={}｜结果状态={state}",
            keyword,
            if by_sha { "SHA256" } else { "路径" },
            if scope == 1 { "所有管理目录" } else { "当前结果" }
        ),
    );
    if scope != 1 || state != 0 {
        // 扫描结果视图与 Python 版一致：范围下拉不改变“只过滤本次结果”的行为。
        clear_hash_multi_view();
        ui.set_hash_page(1);
        refresh_hash_rows(ui);
        hash_trace(ui, 0, "[结果] 搜索：已切换为当前结果过滤");
        return;
    }

    let generation = HASH_SEARCH_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let roots: Vec<HashRootEntry> = HASH_ROOTS
        .lock()
        .unwrap()
        .iter()
        .filter(|root| root.enabled)
        .cloned()
        .collect();
    if roots.is_empty() {
        hash_trace(ui, 1, "[结果] 搜索：跳过（没有可用的管理目录库）");
        show_warning("还没有可搜的库。先扫描几个目录，它们会自动记进「已管理目录」。");
        ui.set_tool_status("跨库搜索：没有可用的管理目录。".into());
        return;
    }

    let include_missing = ui.get_hash_include_missing();
    ui.set_tool_progress(0);
    ui.set_tool_progress_text("正在跨库搜索…".into());
    ui.set_tool_status(format!("正在跨库搜索 {} 个库…", roots.len()).into());
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let root_count = roots.len();
        let mut rows = Vec::new();
        let mut failed = 0usize;
        for root in &roots {
            // `is_file` 也放后台：断开的网络映射盘上一次 stat 就可能几秒。
            if !root.db.is_file() {
                failed += 1;
                continue;
            }
            match hashscan::search_records(&root.db, &keyword, by_sha, include_missing) {
                Ok(mut part) => {
                    let root_text = root
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_else(|| root.path.display().to_string());
                    for row in &mut part {
                        row.root = root_text.clone();
                    }
                    rows.extend(part);
                }
                Err(_) => failed += 1,
            }
        }
        if HASH_SORT_COLUMN.load(Ordering::SeqCst) > 0 {
            hash_sort_rows(&mut rows);
        } else {
            rows.sort_by(|left, right| {
                left.root
                    .to_lowercase()
                    .cmp(&right.root.to_lowercase())
                    .then_with(|| {
                        left.rel_path
                            .to_lowercase()
                            .cmp(&right.rel_path.to_lowercase())
                    })
            });
        }
        let total = rows.len();
        let _ = slint::invoke_from_event_loop(move || {
            if generation != HASH_SEARCH_GEN.load(Ordering::SeqCst) {
                return;
            }
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_current_page() != 20 {
                return;
            }
            clear_hash_multi_view();
            *HASH_MULTI_ROWS.lock().unwrap() = rows;
            HASH_MULTI_ACTIVE.store(true, Ordering::SeqCst);
            HASH_SELECTED.lock().unwrap().clear();
            HASH_PENDING_WRITE.store(false, Ordering::SeqCst);
            ui.set_hash_page(1);
            refresh_hash_rows(&ui);
            let suffix = if failed > 0 {
                format!("，{failed} 个库读取失败")
            } else {
                String::new()
            };
            ui.set_tool_progress(0);
            ui.set_tool_progress_text("0%".into());
            ui.set_tool_status(
                format!(
                    "跨库搜索：{} 个库，{} 条{}",
                    root_count, total, suffix
                )
                .into(),
            );
            hash_trace(
                &ui,
                if failed == root_count { 2 } else { 0 },
                format!(
                    "[结果] 搜索：库={} 个｜命中={} 条｜读取失败={} 个｜关键字={:?}",
                    root_count, total, failed, keyword
                ),
            );
            if failed == root_count {
                show_error("所有管理目录的数据库都读取失败，请检查库文件是否可访问。");
            }
        });
    });
}

fn hash_row_matches(
    row: &hashscan::DiffRow,
    search: &str,
    search_kind: i32,
    include_missing: bool,
    filter: i32,
) -> bool {
    if !include_missing && row.kind == hashscan::DiffKind::Missing {
        return false;
    }
    if !search.is_empty() {
        let hit = if search_kind == 1 {
            row.sha256
                .as_deref()
                .map(|value| value.to_lowercase().starts_with(search))
                .unwrap_or(false)
        } else {
            row.rel_path.to_lowercase().contains(search)
        };
        if !hit {
            return false;
        }
    }
    match filter {
        1 => matches!(
            row.kind,
            hashscan::DiffKind::New | hashscan::DiffKind::Restored
        ),
        2 => row.kind == hashscan::DiffKind::Changed,
        3 => row.kind == hashscan::DiffKind::Missing,
        // 4 = 补哈希：仅库内缺 SHA256 被补算，不代表文件变化。
        4 => row.kind == hashscan::DiffKind::Filled,
        5 => row
            .sha256
            .as_deref()
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false),
        6 => !row
            .sha256
            .as_deref()
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false),
        _ => true,
    }
}

fn hash_filter_snapshot(ui: &AppWindow) -> HashFilterSnapshot {
    HashFilterSnapshot {
        multi: HASH_MULTI_ACTIVE.load(Ordering::SeqCst),
        search: ui.get_hash_search().to_string().to_lowercase(),
        search_kind: ui.get_hash_search_kind(),
        include_missing: ui.get_hash_include_missing(),
        filter: ui.get_hash_filter(),
    }
}

/// 当前搜索 / 含缺失 / 分类筛选下的全部行（不受分页限制）。
fn hash_filtered_rows(ui: &AppWindow) -> Vec<hashscan::DiffRow> {
    hash_filtered_rows_with(&hash_filter_snapshot(ui))
}

fn hash_filtered_rows_with(snapshot: &HashFilterSnapshot) -> Vec<hashscan::DiffRow> {
    let rows = if snapshot.multi {
        HASH_MULTI_ROWS.lock().unwrap().clone()
    } else {
        HASH_ROWS.lock().unwrap().clone()
    };
    rows.into_iter()
        .filter(|row| snapshot.matches(row))
        .collect()
}

fn hash_filtered_diff_rows_with(snapshot: &HashFilterSnapshot) -> Vec<hashscan::DiffRow> {
    let rows = if snapshot.multi {
        HASH_MULTI_ROWS.lock().unwrap()
    } else {
        HASH_ROWS.lock().unwrap()
    };
    rows.iter()
        .filter(|row| row.kind != hashscan::DiffKind::Same && snapshot.matches(row))
        .cloned()
        .collect()
}

/// 只要数量时不做整行复制；用于「写入数据库」确认框里的“全部差异 N 条”。
fn hash_filtered_count(ui: &AppWindow) -> usize {
    let snapshot = hash_filter_snapshot(ui);
    let rows = if snapshot.multi {
        HASH_MULTI_ROWS.lock().unwrap()
    } else {
        HASH_ROWS.lock().unwrap()
    };
    rows.iter().filter(|row| snapshot.matches(row)).count()
}

/// 当前页的差异行（直接按筛选结果取当前页，避免先克隆全表）。
fn hash_filtered_page_rows(ui: &AppWindow) -> Vec<hashscan::DiffRow> {
    let snapshot = hash_filter_snapshot(ui);
    let rows = if snapshot.multi {
        HASH_MULTI_ROWS.lock().unwrap()
    } else {
        HASH_ROWS.lock().unwrap()
    };
    let total = rows.iter().filter(|row| snapshot.matches(row)).count();
    let pages = total.div_ceil(HASH_PAGE_SIZE).max(1);
    let page = ui.get_hash_page().clamp(1, pages as i32);
    let start = (page as usize - 1) * HASH_PAGE_SIZE;
    let end = (start + HASH_PAGE_SIZE).min(total);
    rows.iter()
        .filter(|row| snapshot.matches(row))
        .skip(start)
        .take(end.saturating_sub(start))
        .cloned()
        .collect()
}

/// 「全选全部」只需要 key，不需要把整行复制出来；直接在结果表上扫描并
/// 构造小写路径集合，避免百万行时在 UI 线程 clone 一整张表。
fn hash_filtered_keys(ui: &AppWindow) -> HashSet<String> {
    let snapshot = hash_filter_snapshot(ui);
    let rows = if snapshot.multi {
        HASH_MULTI_ROWS.lock().unwrap()
    } else {
        HASH_ROWS.lock().unwrap()
    };
    rows.iter()
        .filter(|row| snapshot.matches(row))
        .map(|row| row.rel_path.to_lowercase())
        .collect()
}

/// 当前页的行（按分页大小截取，页码越界时取最后一页）。
fn hash_page_rows(ui: &AppWindow, filtered: &[hashscan::DiffRow]) -> Vec<hashscan::DiffRow> {
    let pages = filtered.len().div_ceil(HASH_PAGE_SIZE).max(1);
    let page = ui.get_hash_page().clamp(1, pages as i32);
    let start = (page as usize - 1) * HASH_PAGE_SIZE;
    let end = (start + HASH_PAGE_SIZE).min(filtered.len());
    filtered.get(start..end).unwrap_or(&[]).to_vec()
}

fn hash_diff_rows(rows: Vec<hashscan::DiffRow>) -> Vec<hashscan::DiffRow> {
    rows.into_iter()
        .filter(|row| row.kind != hashscan::DiffKind::Same)
        .collect()
}

/// 写库确认框的分项计数：新增（含恢复）/ 内容变更 / 补哈希 / 删除记录。
/// 补哈希要单独报，否则用户会以为这些记录是内容变了才被更新。
fn hash_write_counts(rows: &[hashscan::DiffRow]) -> (usize, usize, usize, usize) {
    let added = rows
        .iter()
        .filter(|row| {
            matches!(
                row.kind,
                hashscan::DiffKind::New | hashscan::DiffKind::Restored
            )
        })
        .count();
    let changed = rows
        .iter()
        .filter(|row| row.kind == hashscan::DiffKind::Changed)
        .count();
    let filled = rows
        .iter()
        .filter(|row| row.kind == hashscan::DiffKind::Filled)
        .count();
    let removed = rows
        .iter()
        .filter(|row| row.kind == hashscan::DiffKind::Missing)
        .count();
    (added, changed, filled, removed)
}

fn write_hash_rows(
    ui: &AppWindow,
    db: PathBuf,
    rows: Vec<hashscan::DiffRow>,
    note: &'static str,
) {
    if rows.is_empty() {
        hash_trace(ui, 1, "[结果] 写入数据库：跳过（没有可写回的差异行）");
        show_info("写入数据库", "当前选择里没有可写回的差异行。");
        return;
    }
    if ui.get_hash_writing() {
        hash_trace(ui, 1, "[结果] 写入数据库：跳过（已有写入任务）");
        return;
    }
    let total = rows.len();
    hash_trace(
        ui,
        0,
        format!(
            "[操作] 写入数据库｜库={}｜行数={total}｜说明={note}",
            db.display()
        ),
    );
    ui.set_hash_writing(true);
    let status = format!("正在写入数据库：0 / {total} 条…");
    ui.set_tool_status(status.clone().into());
    ui.set_hash_scan_summary(format!("{note}：{status}").into());
    push_tool_log(
        &ui.as_weak(),
        format!("开始{note}：共 {total} 条，本次操作会写入扫描记录"),
        1,
    );

    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let progress_weak = weak.clone();
        let mut last_emit = Instant::now() - Duration::from_secs(1);
        let result = hashscan::write_selected_with_progress(&db, &rows, note, move |done, total| {
            if done == 0 || done == total || last_emit.elapsed() >= Duration::from_millis(120) {
                last_emit = Instant::now();
                let weak = progress_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_tool_status(
                            format!("正在写入数据库：{done} / {total} 条…").into(),
                        );
                    }
                });
            }
        });
        // 写回成功后的“从结果表里移除已写回行”也放在这个后台线程：
        // 百万行时在 UI 线程 retain + 再扫一遍，足够让窗口卡住。
        let remaining = if result.is_ok() {
            let written: HashSet<String> = rows
                .iter()
                .map(|row| row.rel_path.to_lowercase())
                .collect();
            {
                let mut selected = HASH_SELECTED.lock().unwrap();
                selected.retain(|key| !written.contains(key));
            }
            let mut current = HASH_ROWS.lock().unwrap();
            current.retain(|row| !written.contains(&row.rel_path.to_lowercase()));
            Some(
                current
                    .iter()
                    .filter(|row| row.kind != hashscan::DiffKind::Same)
                    .count(),
            )
        } else {
            None
        };
        let finish_weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = finish_weak.upgrade() {
                finish_hash_write(&ui, &db, result, remaining);
            }
        });
    });
}

fn finish_hash_write(
    ui: &AppWindow,
    db: &Path,
    result: Result<hashscan::WriteSummary, String>,
    remaining: Option<usize>,
) {
    ui.set_hash_writing(false);
    match result {
        Ok(summary) => {
            let text = format!(
                "已写入数据库：新增 {}｜更新 {}｜标记缺失 {}｜跳过 {}",
                summary.added, summary.updated, summary.removed, summary.skipped
            );
            hash_trace(
                ui,
                0,
                format!("[结果] 写入数据库：成功｜库={}｜{text}", db.display()),
            );
            let remaining = remaining.unwrap_or(0);
            HASH_PENDING_WRITE.store(remaining > 0, Ordering::SeqCst);
            refresh_hash_rows(ui);
            refresh_hash_info(ui);
            // 只读预检时目标库可能还不存在；写回成功后把它登记进管理目录，
            // 否则下一次打开管理弹窗看不到这个刚建好的库。
            // 登记要读库统计，放到后台，避免大库 / 网络盘写完后 UI 假死。
            if let Some(source) = hash_source_root(ui) {
                let db_for_root = db.to_path_buf();
                std::thread::spawn(move || {
                    upsert_hash_root(&source, &db_for_root, Some("写入数据库"), true);
                });
            }
            push_tool_log(&ui.as_weak(), text.clone(), 1);
            ui.set_hash_scan_summary(
                if remaining == 0 {
                    format!("{text}（本次差异已全部写回，本次写入已记入扫描记录）")
                } else {
                    format!("{text}（还剩 {remaining} 条差异未写回；本次写入已记入扫描记录）")
                }
                .into(),
            );
            ui.set_tool_status(text.into());
        }
        Err(error) => {
            let text = format!("写入数据库失败：{error}");
            ui.set_tool_status(text.clone().into());
            hash_trace(
                ui,
                2,
                format!("[结果] 写入数据库：失败｜库={}｜错误={error}", db.display()),
            );
            push_tool_log(&ui.as_weak(), text, 2);
            show_error(&error);
        }
    }
}

fn refresh_hash_info(ui: &AppWindow) {
    // 库概况是整表聚合，遇到大库或网络盘时不能放在 UI 线程；
    // 统一走代际号保护的异步统计，避免扫描结束/写库后窗口被标记「未响应」。
    schedule_hash_info(&ui.as_weak());
}

/// 管理列表的行选择：Ctrl 加/减单选，Shift 以上次点击为锚点连选。
/// Shift 只做并集，不取消已选中的其它行；Ctrl 与普通点击都会移动锚点。
fn hash_select_root(index: usize, ctrl: bool, shift: bool) {
    let mut selection = HASH_ROOT_SELECTION.lock().unwrap();
    if shift {
        let anchor = HASH_ROOT_ANCHOR.load(Ordering::SeqCst);
        let start = if anchor >= 0 { anchor as usize } else { index };
        let (low, high) = (start.min(index), start.max(index));
        for value in low..=high {
            if !selection.contains(&value) {
                selection.push(value);
            }
        }
    } else if ctrl {
        if let Some(position) = selection.iter().position(|value| *value == index) {
            selection.remove(position);
        } else {
            selection.push(index);
        }
        HASH_ROOT_ANCHOR.store(index as i32, Ordering::SeqCst);
    } else {
        *selection = vec![index];
        HASH_ROOT_ANCHOR.store(index as i32, Ordering::SeqCst);
    }
    selection.sort_unstable();
    selection.dedup();
}

/// 首列复选框：勾选 / 取消勾选即加入 / 移出选区（与 Python Treeview 一致）。
fn hash_check_root(index: usize, checked: bool) {
    let mut selection = HASH_ROOT_SELECTION.lock().unwrap();
    if checked {
        if !selection.contains(&index) {
            selection.push(index);
        }
    } else {
        selection.retain(|value| *value != index);
    }
    selection.sort_unstable();
    HASH_ROOT_ANCHOR.store(index as i32, Ordering::SeqCst);
}

fn selected_hash_roots() -> Vec<HashRootEntry> {
    load_hash_roots();
    let entries = HASH_ROOTS.lock().unwrap().clone();
    let selection = HASH_ROOT_SELECTION.lock().unwrap().clone();
    selection.iter().filter_map(|index| entries.get(*index).cloned()).collect()
}

/// 只从管理配置里移除路径键，不触碰硬盘上的目录、文件或 filehash.db。
fn remove_hash_roots(ui: &AppWindow, keys: &[String]) -> usize {
    let keys: HashSet<&str> = keys.iter().map(String::as_str).collect();
    let removed = {
        let mut roots = HASH_ROOTS.lock().unwrap();
        let before = roots.len();
        roots.retain(|root| !keys.contains(hash_path_key(&root.path).as_str()));
        before - roots.len()
    };
    HASH_ROOT_SELECTION.lock().unwrap().clear();
    HASH_ROOT_ANCHOR.store(-1, Ordering::SeqCst);
    ui.set_hash_manage_selected(-1);
    save_hash_roots();
    refresh_hash_roots(ui);
    removed
}

/// 单击 / 右键选中的那一行；没有时回退到当前多选的第一项。
fn action_hash_root(ui: &AppWindow) -> Option<HashRootEntry> {
    let entries = HASH_ROOTS.lock().unwrap().clone();
    let index = ui.get_hash_manage_selected();
    if index >= 0 {
        if let Some(entry) = entries.get(index as usize) {
            return Some(entry.clone());
        }
    }
    selected_hash_roots().first().cloned()
}

/// 管理列表的「最后扫描」：相对时间 + 括号内绝对时间。
/// 扫描 / 补哈希 / 合并的进度消息。百分比变化或距上次超过 250ms 才丢回 UI，
/// 避免几千个文件时把事件循环刷爆。
fn hash_progress_reporter(
    weak: slint::Weak<AppWindow>,
    noun: &'static str,
    all_files: Option<usize>,
) -> impl FnMut(usize, usize) {
    let mut last_percent = -1i32;
    let mut last_at = Instant::now();
    move |done: usize, total: usize| {
        let percent = if total == 0 {
            0
        } else {
            ((done.saturating_mul(100) / total).min(100)) as i32
        };
        let now = Instant::now();
        if percent == last_percent && now.duration_since(last_at) < Duration::from_millis(250) {
            return;
        }
        last_percent = percent;
        last_at = now;
        let text = if let Some(all) = all_files {
            format!("未算 {}/{}", total.saturating_sub(done), all)
        } else if total == 0 {
            format!("0 {noun}")
        } else {
            format!("{done}/{total} {noun}（{percent}%）")
        };
        // 进度回调是扫描线程里最频繁的写点：只更新会话里的两个轻量字段，
        // 不复制结果表、不碰 UI 模型。这样切走期间再切回来也能直接显示当前进度。
        if let Some(state) = HASH_PAGE_STATE.lock().unwrap().as_mut() {
            state.progress = percent;
            state.progress_text = text.clone();
        }
        let ui_weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_tool_progress(percent);
                ui.set_tool_progress_text(text.into());
            }
        });
    }
}

fn hash_relative_time(last_scan: f64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    hash_relative_time_at(last_scan, now)
}

/// 底栏摘要用的短相对时间：只保留“3天前”，不附绝对时间。
fn hash_relative_short(last_scan: f64) -> String {
    if last_scan <= 0.0 {
        return "—".into();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let seconds = (now - last_scan).max(0.0) as u64;
    if seconds < 60 {
        return "刚刚".into();
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}分钟");
    }
    let hours = seconds / 3600;
    if hours < 24 {
        return format!("{hours}小时");
    }
    let days = seconds / 86400;
    if days < 7 {
        return format!("{days}天");
    }
    if days < 30 {
        return format!("{}周", days / 7);
    }
    if days < 365 {
        return format!("{}个月", days / 30);
    }
    format!("{}年", days / 365)
}

fn hash_relative_time_at(last_scan: f64, now: f64) -> String {
    if last_scan <= 0.0 {
        return "—".into();
    }
    let stamp = hashscan::fmt_time(Some(last_scan));
    if stamp.is_empty() {
        return "—".into();
    }
    let seconds = (now - last_scan).max(0.0) as u64;
    if seconds < 60 {
        return format!("刚刚（{stamp}）");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}分钟前（{stamp}）");
    }
    let hours = seconds / 3600;
    if hours < 24 {
        return format!("{hours}小时前（{stamp}）");
    }
    let days = seconds / 86400;
    if days < 7 {
        return format!("{days}天前（{stamp}）");
    }
    if days < 30 {
        return format!("{}周前（{stamp}）", days / 7);
    }
    if days < 365 {
        return format!("{}个月前（{stamp}）", days / 30);
    }
    format!("{}年前（{stamp}）", days / 365)
}

/// 管理弹窗打开时把缺库条目自动禁用：保留在列表里标红可查，
/// 但不再参与跨库检索 / 合并；库恢复后用户可手动重新启用。
///
/// 真正的 `is_file` / 整库统计统一放到 `refresh_hash_roots` 的后台任务里，
/// 这里保留空实现只是为了让旧调用点语义清晰：UI 线程绝不再逐个 stat 网络库。
fn disable_missing_hash_roots() {}

/// 只用内存里的缓存重建管理列表；所有 `is_file` / `db_info` 都在后台任务中完成。
fn rebuild_hash_roots_model(ui: &AppWindow) {
    let entries = HASH_ROOTS.lock().unwrap().clone();
    {
        let mut selection = HASH_ROOT_SELECTION.lock().unwrap();
        selection.retain(|index| *index < entries.len());
    }
    if HASH_ROOT_ANCHOR.load(Ordering::SeqCst) >= entries.len() as i32 {
        HASH_ROOT_ANCHOR.store(-1, Ordering::SeqCst);
    }
    let selection = HASH_ROOT_SELECTION.lock().unwrap().clone();
    let missing = HASH_ROOT_MISSING.lock().unwrap().clone();
    let current_selected = ui.get_hash_manage_selected();
    let options: Vec<slint::SharedString> = entries
        .iter()
        .map(|entry| entry.path.to_string_lossy().to_string().into())
        .collect();
    ui.set_hash_root_options(ModelRc::new(VecModel::from(options)));
    let model: Vec<HashRoot> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let db_missing = missing.contains(&hash_path_key(&entry.db));
            // 优先用扫描时登记进配置的统计；旧条目没有缓存时先显示“读取中”，
            // 由后台任务补统计，避免在 UI 线程打开 SQLite 做整表聚合。
            let (files, active, last_scan) = if db_missing {
                (0usize, 0usize, entry.last_scan)
            } else {
                (entry.files, entry.active, entry.last_scan)
            };
            let mode = if entry.mode.is_empty() {
                if last_scan > 0.0 { "完整建档·改库校验" } else { "—" }
            } else {
                entry.mode.as_str()
            };
            HashRoot {
                checked: selection.contains(&index),
                path: entry.path.to_string_lossy().to_string().into(),
                db: entry
                    .db
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_else(|| entry.db.to_string_lossy().to_string())
                    .into(),
                records: if db_missing {
                    "缺库".into()
                } else if files == 0 && entry.last_scan <= 0.0 {
                    "读取中…".into()
                } else {
                    format!("有效 {active} / 共 {files}").into()
                },
                last: if db_missing {
                    "—".into()
                } else if files == 0 && entry.last_scan <= 0.0 {
                    "读取中…".into()
                } else {
                    hash_relative_time(last_scan).into()
                },
                mode: mode.into(),
                enabled: entry.enabled,
                db_missing,
            }
        })
        .collect();
    ui.set_hash_roots(ModelRc::new(VecModel::from(model)));
    let next_selected = if current_selected >= 0
        && selection.contains(&(current_selected as usize))
    {
        current_selected
    } else {
        selection.first().map_or(-1, |index| *index as i32)
    };
    ui.set_hash_manage_selected(next_selected);
    ui.set_hash_root_config(hash_root_config_path().to_string_lossy().to_string().into());
}

fn refresh_hash_roots(ui: &AppWindow) {
    load_hash_roots();
    rebuild_hash_roots_model(ui);

    // 列表先按缓存立即渲染；缺库检查、旧条目的整库统计全部放后台。
    // 网络盘断开时 `is_file` 本身就可能卡几秒，不能让它回到 UI 线程。
    let generation = HASH_ROOTS_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let entries = HASH_ROOTS.lock().unwrap().clone();
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        // 连点选择 / 刷新时只让最后一代真正去 stat 各库，避免几十个线程同时
        // 排队打网络盘。
        std::thread::sleep(Duration::from_millis(120));
        if generation != HASH_ROOTS_GEN.load(Ordering::SeqCst) {
            return;
        }
        struct Stat {
            root_key: String,
            db_key: String,
            missing: bool,
            enabled: Option<bool>,
            files: Option<usize>,
            active: Option<usize>,
            last_scan: Option<f64>,
        }
        let mut stats = Vec::with_capacity(entries.len());
        for entry in &entries {
            let missing = !entry.db.is_file();
            let mut enabled = None;
            let mut files = None;
            let mut active = None;
            let mut last_scan = None;
            if missing {
                if entry.enabled {
                    enabled = Some(false);
                }
            } else if entry.files == 0 {
                let info = hashscan::db_info(&entry.db);
                files = Some(info.records);
                active = Some(info.active);
                last_scan = Some(info.last_scan);
            }
            stats.push(Stat {
                root_key: hash_path_key(&entry.path),
                db_key: hash_path_key(&entry.db),
                missing,
                enabled,
                files,
                active,
                last_scan,
            });
        }

        let mut changed = false;
        {
            let mut missing_set = HASH_ROOT_MISSING.lock().unwrap();
            missing_set.clear();
            for stat in &stats {
                if stat.missing {
                    missing_set.insert(stat.db_key.clone());
                }
            }
        }
        {
            let mut roots = HASH_ROOTS.lock().unwrap();
            for stat in &stats {
                let Some(root) = roots
                    .iter_mut()
                    .find(|root| hash_path_key(&root.path) == stat.root_key)
                else {
                    continue;
                };
                if let Some(enabled) = stat.enabled {
                    if root.enabled {
                        root.enabled = enabled;
                        changed = true;
                    }
                }
                if let Some(files) = stat.files {
                    root.files = files;
                }
                if let Some(active) = stat.active {
                    root.active = active;
                }
                if let Some(last_scan) = stat.last_scan {
                    root.last_scan = last_scan;
                }
            }
        }
        if changed {
            save_hash_roots();
        }

        let _ = slint::invoke_from_event_loop(move || {
            if generation != HASH_ROOTS_GEN.load(Ordering::SeqCst) {
                return;
            }
            if let Some(ui) = weak.upgrade() {
                rebuild_hash_roots_model(&ui);
            }
        });
    });
}

fn mirror_row_matches(kind: hashscan::MirrorKind, filter: i32) -> bool {
    match filter {
        1 => kind == hashscan::MirrorKind::UpdateLeft,
        2 => kind == hashscan::MirrorKind::UpdateRight,
        3 => kind == hashscan::MirrorKind::Different,
        4 => kind == hashscan::MirrorKind::OnlyLeft,
        5 => kind == hashscan::MirrorKind::OnlyRight,
        6 => kind == hashscan::MirrorKind::Same,
        7 => kind == hashscan::MirrorKind::Ambiguous,
        _ => true,
    }
}

#[derive(Default, Clone)]
struct MirrorDirNode {
    key: String,
    /// 保留原始大小写的相对路径；key 只用于折叠 / 去重。
    rel: String,
    name: String,
    has_left: bool,
    has_right: bool,
    children: std::collections::BTreeMap<String, MirrorDirNode>,
    files: Vec<HashMirrorRow>,
}

fn mirror_rel_parts(rel: &str) -> Vec<&str> {
    rel.split(|ch| ch == '\\' || ch == '/')
        .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .collect()
}

fn mirror_base_name(rel: &str) -> String {
    mirror_rel_parts(rel)
        .last()
        .copied()
        .unwrap_or_default()
        .to_string()
}

/// 镜像行某侧的完整路径：根目录 + 相对路径。只由 Rust 侧拼接，UI 不猜盘符。
fn mirror_path_under(root: &Path, rel: &str) -> Option<PathBuf> {
    if rel.trim().is_empty() {
        return None;
    }
    let mut path = root.to_path_buf();
    for part in mirror_rel_parts(rel) {
        path.push(part);
    }
    Some(path)
}

fn mirror_side_path(side: &str, rel: &str) -> Option<PathBuf> {
    let context = HASH_MIRROR_CTX.lock().ok()?.clone()?;
    let root = if side == "left" {
        context.left_root
    } else {
        context.right_root
    };
    mirror_path_under(&root, rel)
}

fn open_mirror_side_folder(ui: &AppWindow, side: &str, rel: &str) {
    let Some(path) = mirror_side_path(side, rel) else {
        show_info("打开所在文件夹", "这一侧没有对应文件。");
        return;
    };
    let mut folder = if path.is_dir() {
        path
    } else {
        match path.parent() {
            Some(parent) => parent.to_path_buf(),
            None => {
                show_info("打开所在文件夹", "无法确定文件所在目录。");
                return;
            }
        }
    };
    // 数据库里可能还有已被删除的历史记录：向上找最近一个真实存在的目录，
    // 这样右键仍然能打开扫描根目录，而不是“点了没反应”。
    while !folder.is_dir() {
        match folder.parent() {
            Some(parent) => folder = parent.to_path_buf(),
            None => {
                show_info(
                    "打开所在文件夹",
                    &format!("文件夹不存在：{}", folder.display()),
                );
                return;
            }
        }
    }
    match open_folder_shell(&folder) {
        Ok(()) => ui.set_tool_status(format!("已打开文件夹：{}", folder.display()).into()),
        Err(error) => show_error(&format!("打开文件夹失败：{error}\n{}", folder.display())),
    }
}

#[cfg(target_os = "windows")]
fn open_folder_shell(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    // 直接走 ShellExecuteW，避免 explorer.exe 启动参数 / 工作目录差异导致“点了没反应”。
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> *mut std::ffi::c_void;
    }
    let operation: Vec<u16> = "open\0".encode_utf16().collect();
    let file: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        )
    };
    if result as isize > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecuteW 返回 {}", result as isize))
    }
}

#[cfg(not(target_os = "windows"))]
fn open_folder_shell(path: &Path) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn copy_mirror_side_path(ui: &AppWindow, side: &str, rel: &str) {
    let Some(path) = mirror_side_path(side, rel) else {
        show_info("复制文件路径", "这一侧没有对应文件。");
        return;
    };
    let text = path.to_string_lossy().to_string();
    match clipboard_win::set_clipboard_string(&text) {
        Ok(()) => {
            let label = if side == "left" { "左侧" } else { "右侧" };
            ui.set_tool_status(format!("已复制{label}文件路径：{text}").into());
        }
        Err(error) => show_error(&format!("复制失败：{error}")),
    }
}

fn mirror_normalized_rel(rel: &str) -> String {
    rel.replace('/', "\\").trim_matches('\\').to_lowercase()
}

fn mirror_rel_is_under(rel: &str, folder: &str) -> bool {
    let Some(rel) = (!rel.trim().is_empty()).then(|| mirror_normalized_rel(rel)) else {
        return false;
    };
    rel == folder || rel.starts_with(&format!("{folder}\\"))
}

fn mirror_scope_matches(scope: &MirrorSyncScope, row: &hashscan::MirrorRow) -> bool {
    match scope {
        MirrorSyncScope::All => true,
        MirrorSyncScope::Row { left, right } => {
            row.left_rel.eq_ignore_ascii_case(left) && row.right_rel.eq_ignore_ascii_case(right)
        }
        MirrorSyncScope::Folder(folder) => {
            let folder = mirror_normalized_rel(folder);
            mirror_rel_is_under(&row.left_rel, &folder) || mirror_rel_is_under(&row.right_rel, &folder)
        }
    }
}

/// 返回 true 表示左 -> 右，false 表示右 -> 左；None 表示该行不参与自动同步。
fn mirror_sync_direction(row: &hashscan::MirrorRow, mode: i32) -> Option<bool> {
    let has_left = !row.left_rel.trim().is_empty();
    let has_right = !row.right_rel.trim().is_empty();
    match mode {
        // 双向：只按修改时间判断；同名同时间但内容不同（无法比较）自动跳过。
        0 => match row.kind {
            hashscan::MirrorKind::UpdateLeft | hashscan::MirrorKind::OnlyLeft if has_left => Some(true),
            hashscan::MirrorKind::UpdateRight | hashscan::MirrorKind::OnlyRight if has_right => Some(false),
            _ => None,
        },
        // 以左边为准：左边存在就覆盖右边；左边缺失时把右边补到左边，避免误删。
        1 => {
            if has_left {
                Some(true)
            } else if has_right {
                Some(false)
            } else {
                None
            }
        }
        // 以右边为准：右边存在就覆盖左边；右边缺失时把左边补到右边。
        2 => {
            if has_right {
                Some(false)
            } else if has_left {
                Some(true)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn build_mirror_sync_plan(mode: i32, scope: MirrorSyncScope) -> Result<MirrorSyncPlan, String> {
    let summary = HASH_MIRROR
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "没有可用的镜像比对结果。".to_string())?;
    let context = HASH_MIRROR_CTX
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "没有可用的镜像比对目录。".to_string())?;
    let mode_label = match mode {
        0 => "双向".to_string(),
        1 => "以左边为准".to_string(),
        2 => "以右边为准".to_string(),
        _ => return Err("无效的同步方式。".to_string()),
    };
    let scope_label = match &scope {
        MirrorSyncScope::All => "全部比对结果".to_string(),
        MirrorSyncScope::Row { .. } => "当前文件".to_string(),
        MirrorSyncScope::Folder(rel) => format!("目录 {}", mirror_base_name(rel)),
    };
    let mut ops = Vec::new();
    let mut skipped = 0usize;
    for row in &summary.rows {
        if !mirror_scope_matches(&scope, row) {
            continue;
        }
        if row.kind == hashscan::MirrorKind::Same {
            skipped += 1;
            continue;
        }
        let Some(left_to_right) = mirror_sync_direction(row, mode) else {
            skipped += 1;
            continue;
        };
        let (src_rel, dst_rel, sha, size, mtime) = if left_to_right {
            let dst = if row.right_rel.trim().is_empty() {
                row.left_rel.clone()
            } else {
                row.right_rel.clone()
            };
            (
                row.left_rel.clone(),
                dst,
                row.left_sha.clone(),
                row.left_size,
                row.left_mtime,
            )
        } else {
            let dst = if row.left_rel.trim().is_empty() {
                row.right_rel.clone()
            } else {
                row.left_rel.clone()
            };
            (
                row.right_rel.clone(),
                dst,
                row.right_sha.clone(),
                row.right_size,
                row.right_mtime,
            )
        };
        if src_rel.trim().is_empty() {
            skipped += 1;
            continue;
        }
        ops.push(MirrorSyncOp {
            left_to_right,
            src_rel,
            dst_rel,
            sha,
            size,
            mtime,
        });
    }
    Ok(MirrorSyncPlan {
        context,
        ops,
        skipped,
        mode_label,
        scope_label,
    })
}

fn copy_mirror_file(src: &Path, dst: &Path) -> Result<(), String> {
    let metadata = fs::metadata(src).map_err(|error| format!("读取源文件失败：{error}"))?;
    if !metadata.is_file() {
        return Err("源路径不是文件。".to_string());
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("创建目标目录失败：{error}"))?;
    }
    fs::copy(src, dst).map_err(|error| format!("复制失败：{error}"))?;
    // 保留源文件修改时间，否则下一次镜像比对会误判为“目标侧更新”。
    if let Ok(modified) = metadata.modified() {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(dst)
            .map_err(|error| format!("打开目标文件失败：{error}"))?;
        file.set_times(fs::FileTimes::new().set_modified(modified))
            .map_err(|error| format!("写入目标时间戳失败：{error}"))?;
    }
    Ok(())
}

fn execute_mirror_sync(weak: &slint::Weak<AppWindow>, plan: MirrorSyncPlan) {
    if HASH_MIRROR_SYNCING.swap(true, Ordering::SeqCst) {
        show_info("同步进行中", "上一次同步还没有结束，请稍候。");
        return;
    }
    if let Some(ui) = weak.upgrade() {
        ui.set_hash_mirror_syncing(true);
    }
    let weak = weak.clone();
    std::thread::spawn(move || {
        let mut copied = 0usize;
        let mut failed = 0usize;
        let mut errors = Vec::new();
        let mut left_records = Vec::new();
        let mut right_records = Vec::new();
        for op in &plan.ops {
            let (src_root, dst_root) = if op.left_to_right {
                (&plan.context.left_root, &plan.context.right_root)
            } else {
                (&plan.context.right_root, &plan.context.left_root)
            };
            let Some(src) = mirror_path_under(src_root, &op.src_rel) else {
                failed += 1;
                continue;
            };
            let Some(dst) = mirror_path_under(dst_root, &op.dst_rel) else {
                failed += 1;
                continue;
            };
            match copy_mirror_file(&src, &dst) {
                Ok(()) => {
                    copied += 1;
                    let record = hashscan::SyncedRecord {
                        rel_path: op.dst_rel.clone(),
                        sha256: op.sha.clone(),
                        size: op.size,
                        mtime: op.mtime,
                    };
                    if op.left_to_right {
                        right_records.push(record);
                    } else {
                        left_records.push(record);
                    }
                }
                Err(error) => {
                    failed += 1;
                    if errors.len() < 5 {
                        errors.push(format!("{}：{error}", op.src_rel));
                    }
                }
            }
        }
        let mut db_errors = Vec::new();
        if let Err(error) = hashscan::write_synced_records(&plan.context.left_db, &left_records) {
            db_errors.push(format!("左库回写失败：{error}"));
        }
        if let Err(error) = hashscan::write_synced_records(&plan.context.right_db, &right_records) {
            db_errors.push(format!("右库回写失败：{error}"));
        }
        let mut message = format!(
            "同步方式：{}；范围：{}\n复制 {} 个文件，跳过 {} 条，失败 {} 条。",
            plan.mode_label, plan.scope_label, copied, plan.skipped, failed
        );
        if !errors.is_empty() {
            message.push_str("\n\n失败示例：\n");
            message.push_str(&errors.join("\n"));
        }
        if !db_errors.is_empty() {
            message.push_str("\n\n");
            message.push_str(&db_errors.join("\n"));
        }
        let _ = slint::invoke_from_event_loop(move || {
            HASH_MIRROR_SYNCING.store(false, Ordering::SeqCst);
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_hash_mirror_syncing(false);
            run_hash_mirror(&ui, false);
            ui.set_tool_status(
                format!("镜像同步完成：复制 {copied} 个文件，失败 {failed} 条").into(),
            );
            show_info("同步完成", &message);
        });
    });
}

fn prepare_mirror_sync(_ui: &AppWindow, mode: i32, scope: MirrorSyncScope) {
    if HASH_MIRROR_SYNCING.load(Ordering::SeqCst) {
        show_info("同步进行中", "上一次同步还没有结束，请稍候。");
        return;
    }
    let plan = match build_mirror_sync_plan(mode, scope) {
        Ok(plan) => plan,
        Err(error) => {
            show_error(&error);
            return;
        }
    };
    if plan.ops.is_empty() {
        show_info(
            "无需同步",
            &format!(
                "{}：没有可自动同步的文件。\n双向同步会跳过「无法比较」的行；这类文件请右键选择以左边 / 右边为准。",
                plan.scope_label
            ),
        );
        return;
    }
    let message = format!(
        "同步方式：{}（{}）\n将复制 {} 个文件，跳过 {} 条（内容一致或无法比较）。\n目标侧同名文件会被覆盖，源文件修改时间会保留。\n\n是否继续？",
        plan.mode_label, plan.scope_label, plan.ops.len(), plan.skipped
    );
    request_confirm(&message, PendingAction::HashMirrorSync(Box::new(plan)));
}

fn hash_mirror_file_row(row: &hashscan::MirrorRow) -> HashMirrorRow {
    HashMirrorRow {
        kind: row.kind.code(),
        left_rel: row.left_rel.clone().into(),
        right_rel: row.right_rel.clone().into(),
        left_name: mirror_base_name(&row.left_rel).into(),
        right_name: mirror_base_name(&row.right_rel).into(),
        left_size: row.left_size.map(hash_size_text).unwrap_or_default().into(),
        right_size: row.right_size.map(hash_size_text).unwrap_or_default().into(),
        left_time: hashscan::fmt_time(row.left_mtime).into(),
        right_time: hashscan::fmt_time(row.right_mtime).into(),
        left_sha: row.left_sha.clone().into(),
        right_sha: row.right_sha.clone().into(),
        has_left: !row.left_rel.is_empty(),
        has_right: !row.right_rel.is_empty(),
        is_dir: false,
        depth: 0,
        expanded: false,
        dir_key: "".into(),
        selected: false,
    }
}

fn mirror_row_key(left: &str, right: &str) -> String {
    format!("{left}|{right}")
}

/// 按「主路径」建目录树：左边有就用左路径，只在右边就用右路径。
/// 目录行左右两侧共用同一套节点，某侧没有该目录时该侧显示空占位。
fn build_mirror_tree(rows: &[HashMirrorRow]) -> MirrorDirNode {
    let mut root = MirrorDirNode::default();
    for row in rows {
        let placement = if !row.left_rel.is_empty() {
            row.left_rel.as_str()
        } else {
            row.right_rel.as_str()
        };
        let parts = mirror_rel_parts(placement);
        if parts.is_empty() {
            continue;
        }
        let mark_left = row.kind != 4; // 4 = 只在右边
        let mark_right = row.kind != 3; // 3 = 只在左边
        let mut node = &mut root;
        let mut prefix = String::new();
        for part in &parts[..parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('\\');
            }
            prefix.push_str(part);
            let key = prefix.to_lowercase();
            let child = node
                .children
                .entry(key.clone())
                .or_insert_with(|| MirrorDirNode {
                    key,
                    rel: prefix.clone(),
                    name: (*part).to_string(),
                    ..Default::default()
                });
            child.has_left |= mark_left;
            child.has_right |= mark_right;
            node = child;
        }
        node.files.push(row.clone());
    }
    root
}

fn push_mirror_file(out: &mut Vec<HashMirrorRow>, row: &HashMirrorRow, depth: i32) {
    let mut file = row.clone();
    file.depth = depth;
    file.is_dir = false;
    file.expanded = false;
    file.dir_key = "".into();
    out.push(file);
}

fn mirror_file_sort_key(row: &HashMirrorRow) -> &str {
    if row.has_left {
        row.left_name.as_str()
    } else {
        row.right_name.as_str()
    }
}

fn flatten_mirror_tree(
    node: &MirrorDirNode,
    depth: i32,
    collapsed: &HashSet<String>,
    out: &mut Vec<HashMirrorRow>,
) {
    // 同级目录按 Windows 资源管理器的自然顺序排列（9 在 10 前，大小写不敏感），
    // 再把该层文件排在子目录之后，保持「目录在前、文件在后」的目录树阅读顺序。
    let mut children: Vec<&MirrorDirNode> = node.children.values().collect();
    children.sort_by(|a, b| {
        fsops::natural_cmp(&a.name, &b.name).then_with(|| a.key.cmp(&b.key))
    });
    for child in children {
        let expanded = !collapsed.contains(&child.key);
        out.push(HashMirrorRow {
            kind: 6,
            left_rel: if child.has_left {
                child.rel.clone().into()
            } else {
                "".into()
            },
            right_rel: if child.has_right {
                child.rel.clone().into()
            } else {
                "".into()
            },
            left_name: if child.has_left {
                child.name.clone().into()
            } else {
                "".into()
            },
            right_name: if child.has_right {
                child.name.clone().into()
            } else {
                "".into()
            },
            left_size: "".into(),
            right_size: "".into(),
            left_time: "".into(),
            right_time: "".into(),
            left_sha: "".into(),
            right_sha: "".into(),
            has_left: child.has_left,
            has_right: child.has_right,
            is_dir: true,
            depth,
            expanded,
            dir_key: child.key.clone().into(),
            selected: false,
        });
        if expanded {
            flatten_mirror_tree(child, depth + 1, collapsed, out);
        }
    }
    let mut root_files = node.files.clone();
    root_files.sort_by(|a, b| {
        fsops::natural_cmp(mirror_file_sort_key(a), mirror_file_sort_key(b))
            .then_with(|| fsops::natural_cmp(&a.left_rel, &b.left_rel))
            .then_with(|| fsops::natural_cmp(&a.right_rel, &b.right_rel))
            .then_with(|| a.kind.cmp(&b.kind))
    });
    for file in &root_files {
        push_mirror_file(out, file, depth);
    }
}

fn refresh_hash_mirror(ui: &AppWindow) {
    // 用 Arc 共享比对结果：以前这里每次都 clone 整张表，展开/收起目录或切筛选
    // 都会在 UI 线程复制几十万行，数据量一大就会卡到「无响应」。
    let summary = HASH_MIRROR
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| Arc::new(hashscan::MirrorSummary::default()));
    let filter = ui.get_hash_mirror_filter();
    let context = HASH_MIRROR_CTX.lock().unwrap().clone();
    let collapsed = HASH_MIRROR_COLLAPSED.lock().unwrap().clone();
    let selected = HASH_MIRROR_SELECTED.lock().unwrap().clone();
    let mut shown = 0usize;
    let file_rows: Vec<HashMirrorRow> = summary
        .rows
        .iter()
        .filter(|row| mirror_row_matches(row.kind, filter))
        // 对比弹窗同样是 ScrollView + for 全量建行；3000 行在慢机/调试版上
        // 已经能卡好几秒，先只渲染 1000 行，统计数字仍按全量显示。
        .take(1000)
        .map(|row| {
            shown += 1;
            let mut ui_row = hash_mirror_file_row(row);
            ui_row.selected = selected
                .as_ref()
                .is_some_and(|key| *key == mirror_row_key(&row.left_rel, &row.right_rel));
            ui_row
        })
        .collect();
    let tree = build_mirror_tree(&file_rows);
    let mut rows = Vec::new();
    flatten_mirror_tree(&tree, 0, &collapsed, &mut rows);
    ui.set_hash_mirror_rows(ModelRc::new(VecModel::from(rows)));
    let plain_diff = summary
        .different
        .saturating_sub(summary.update_left + summary.update_right);
    let total = summary.rows.len();
    ui.set_hash_mirror_count_all(total as i32);
    ui.set_hash_mirror_count_left_newer(summary.update_left as i32);
    ui.set_hash_mirror_count_right_newer(summary.update_right as i32);
    ui.set_hash_mirror_count_different(plain_diff as i32);
    ui.set_hash_mirror_count_only_left(summary.left_only as i32);
    ui.set_hash_mirror_count_only_right(summary.right_only as i32);
    ui.set_hash_mirror_count_same(summary.same as i32);
    ui.set_hash_mirror_count_ambiguous(summary.ambiguous as i32);
    let note = if shown < total && filter == 0 {
        format!("，仅渲染前 {shown} 条")
    } else {
        String::new()
    };
    ui.set_hash_mirror_summary(
        format!(
            "全部 {total}｜一致 {}｜左侧更新 {}｜右侧更新 {}｜内容不同 {}｜无法比较 {}｜只在左边 {}｜只在右边 {}{note}",
            summary.same,
            summary.update_left,
            summary.update_right,
            plain_diff,
            summary.ambiguous,
            summary.left_only,
            summary.right_only
        )
        .into(),
    );
    ui.set_hash_mirror_left_count(format!("{} 条", summary.left_records).into());
    ui.set_hash_mirror_right_count(format!("{} 条", summary.right_records).into());
    if let Some(context) = context {
        ui.set_hash_mirror_left(context.left_root.to_string_lossy().to_string().into());
        ui.set_hash_mirror_right(context.right_root.to_string_lossy().to_string().into());
        ui.set_hash_mirror_mode(context.mode);
    }
}

fn toggle_hash_mirror_dir(ui: &AppWindow, key: String) {
    if key.is_empty() {
        return;
    }
    {
        let mut collapsed = HASH_MIRROR_COLLAPSED.lock().unwrap();
        if !collapsed.remove(&key) {
            collapsed.insert(key);
        }
    }
    refresh_hash_mirror(ui);
}

fn collect_mirror_dir_keys(node: &MirrorDirNode, keys: &mut HashSet<String>) {
    for child in node.children.values() {
        keys.insert(child.key.clone());
        collect_mirror_dir_keys(child, keys);
    }
}

/// 当前比对结果里的全部目录键（含顶层），用于“全部收起”。
fn mirror_all_dir_keys() -> HashSet<String> {
    let summary = HASH_MIRROR.lock().unwrap();
    let Some(summary) = summary.as_ref() else {
        return HashSet::new();
    };
    let rows: Vec<HashMirrorRow> = summary.rows.iter().take(3000).map(hash_mirror_file_row).collect();
    let tree = build_mirror_tree(&rows);
    let mut keys = HashSet::new();
    collect_mirror_dir_keys(&tree, &mut keys);
    keys
}

fn expand_all_hash_mirror_dirs(ui: &AppWindow) {
    HASH_MIRROR_COLLAPSED.lock().unwrap().clear();
    refresh_hash_mirror(ui);
}

fn collapse_all_hash_mirror_dirs(ui: &AppWindow) {
    let keys = mirror_all_dir_keys();
    let mut collapsed = HASH_MIRROR_COLLAPSED.lock().unwrap();
    collapsed.clear();
    collapsed.extend(keys);
    drop(collapsed);
    refresh_hash_mirror(ui);
}

fn run_hash_mirror(ui: &AppWindow, open_after: bool) {
    let Some(context) = HASH_MIRROR_CTX.lock().unwrap().clone() else {
        show_error("没有可用的镜像比对目录。");
        return;
    };
    let generation = HASH_MIRROR_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    ui.set_tool_status("正在比对两个库，请稍候…".into());
    ui.set_tool_progress(0);
    ui.set_tool_progress_text("正在比对镜像库…".into());
    let weak = ui.as_weak();
    // 两个库的全量读取 + 逐条比对可能持续数秒到数十秒，必须离开 UI 线程；
    // 完成后只把汇总结果丢回 UI，表格仍只渲染前 3000 条。
    std::thread::spawn(move || {
        let result = if context.mode == 1 {
            hashscan::compare_dbs_by_hash(&context.left_db, &context.right_db)
        } else {
            hashscan::compare_dbs(&context.left_db, &context.right_db, true)
        };
        let _ = slint::invoke_from_event_loop(move || {
            if generation != HASH_MIRROR_GEN.load(Ordering::SeqCst) {
                return;
            }
            let Some(ui) = weak.upgrade() else { return; };
            match result {
                Ok(summary) => {
                    *HASH_MIRROR.lock().unwrap() = Some(Arc::new(summary));
                    HASH_MIRROR_COLLAPSED.lock().unwrap().clear();
                    HASH_MIRROR_SELECTED.lock().unwrap().take();
                    ui.set_hash_mirror_filter(0);
                    ui.set_tool_progress(0);
                    ui.set_tool_progress_text("0%".into());
                    refresh_hash_mirror(&ui);
                    if open_after {
                        ui.set_hash_mirror_open(true);
                    }
                    let total = HASH_MIRROR
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|summary| summary.rows.len())
                        .unwrap_or(0);
                    ui.set_tool_status(format!("镜像比对完成：{total} 条").into());
                }
                Err(error) => {
                    ui.set_tool_progress(0);
                    ui.set_tool_progress_text("0%".into());
                    ui.set_tool_status(format!("镜像比对失败：{error}").into());
                    show_error(&error);
                }
            }
        });
    });
}

fn open_hash_mirror(
    ui: &AppWindow,
    left_root: PathBuf,
    left_db: PathBuf,
    right_root: PathBuf,
    right_db: PathBuf,
) {
    *HASH_MIRROR_CTX.lock().unwrap() = Some(MirrorCtx {
        left_root,
        left_db,
        right_db,
        right_root,
        mode: 0,
    });
    run_hash_mirror(ui, true);
}

/// 检查重复：重复组的元信息（表头与统计用）。
#[derive(Clone)]
struct HashDupMeta {
    sha256: String,
    size: Option<u64>,
}

/// 检查重复：列表里的一行文件；表头行没有 entry。
#[derive(Clone)]
struct HashDupEntry {
    full: PathBuf,
    rel: String,
    /// 指向 `HashDupView::metas` 的下标
    group: usize,
    /// 文件字节数；库里没有大小时为 None（显示 —）
    bytes: Option<u64>,
    mtime: f64,
}

impl HashDupEntry {
    fn key(&self) -> String {
        self.full.to_string_lossy().to_lowercase()
    }

    fn path_len(&self) -> usize {
        self.full.to_string_lossy().chars().count()
    }
}

struct HashDupView {
    metas: Vec<HashDupMeta>,
    entries: Vec<HashDupEntry>,
    root_label: String,
    /// 命中重复的文件总数（超过展示上限时提示只显示一部分）
    total_files: usize,
    /// 是否因为行数上限截断了展示
    truncated: bool,
}

/// 重复结果对话框是 ScrollView + for 一次性创建所有行，不是虚拟列表；
/// 2 万行就会让 UI 线程卡十几秒。这里硬性截断，统计仍按全量算。
const HASH_DUP_MAX_ROWS: usize = 1_000;

/// 对话框当前数据；勾选状态单独存 `HASH_DUP_CHECKED`，行数据随时可重建。
static HASH_DUP_DATA: Mutex<Option<HashDupView>> = Mutex::new(None);
/// 与界面行一一对应的文件快照（表头为 None），供复制路径 / 打开 / 定位使用。
static HASH_DUP_SLOTS: Mutex<Vec<Option<HashDupEntry>>> = Mutex::new(Vec::new());
/// 已勾选文件（完整路径小写）。
static HASH_DUP_CHECKED: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
/// 自定义选择模式：点行体即切换勾选。
static HASH_DUP_MANUAL: AtomicBool = AtomicBool::new(false);
/// 批量操作执行中。
static HASH_DUP_BUSY: AtomicBool = AtomicBool::new(false);

/// 生成结果视图：只保留能完整展示的组，超出上限的部分计入 truncated。
fn build_hash_dup_view(root_label: &str, groups: &[DupViewGroup]) -> HashDupView {
    let mut metas = Vec::new();
    let mut entries = Vec::new();
    let mut rows_used = 0usize;
    let mut total_files = 0usize;
    for group in groups {
        total_files += group.files.len();
        // 至少要有「表头 + 1 行文件」才值得建这一组。
        if rows_used + 2 > HASH_DUP_MAX_ROWS {
            continue;
        }
        let mut group_entries = Vec::new();
        for file in &group.files {
            if rows_used + 1 + group_entries.len() >= HASH_DUP_MAX_ROWS {
                break;
            }
            group_entries.push(HashDupEntry {
                full: PathBuf::from(&file.full),
                rel: file.rel.clone(),
                group: metas.len(),
                bytes: file.size.or(group.size),
                mtime: file.mtime.unwrap_or(0.0),
            });
        }
        if group_entries.is_empty() {
            continue;
        }
        metas.push(HashDupMeta {
            sha256: group.sha256.clone(),
            size: group.size,
        });
        rows_used += 1 + group_entries.len();
        entries.extend(group_entries);
    }
    let truncated = total_files > entries.len();
    HashDupView {
        metas,
        entries,
        root_label: root_label.to_string(),
        total_files,
        truncated,
    }
}

/// 把 entries 拼成「组头 + 文件行」，同时按勾选集合写回 checked / partial。
fn compose_hash_dup_rows(
    metas: &[HashDupMeta],
    entries: &[HashDupEntry],
    checked: &HashSet<String>,
) -> (Vec<HashDupRow>, Vec<Option<HashDupEntry>>) {
    let mut rows: Vec<HashDupRow> = Vec::new();
    let mut slots: Vec<Option<HashDupEntry>> = Vec::new();
    let mut group_no = 0i32;
    let mut start = 0usize;
    while start < entries.len() {
        let group = entries[start].group;
        let mut end = start + 1;
        while end < entries.len() && entries[end].group == group {
            end += 1;
        }
        let files = &entries[start..end];
        let meta = metas.get(group);
        let on = files.iter().filter(|file| checked.contains(&file.key())).count();

        let size_text = meta
            .and_then(|meta| meta.size)
            .map(hash_size_text)
            .unwrap_or_else(|| "—".into());
        let mut title = format!(
            "重复组 {} · {} 个文件 · {}",
            group_no + 1,
            files.len(),
            size_text
        );
        if let Some(size) = meta.and_then(|meta| meta.size) {
            if files.len() > 1 {
                title.push_str(&format!(
                    " · 可省 {}",
                    hash_size_text(size.saturating_mul(files.len() as u64 - 1))
                ));
            }
        }
        rows.push(HashDupRow {
            header: true,
            checked: on == files.len() && on > 0,
            partial: on > 0 && on < files.len(),
            group: group_no,
            title: title.into(),
            path: "".into(),
            size: "".into(),
            mtime: "".into(),
            dir: "".into(),
            detail: meta
                .map(|meta| meta.sha256.chars().take(12).collect::<String>())
                .unwrap_or_default()
                .into(),
        });
        slots.push(None);

        for file in files {
            rows.push(HashDupRow {
                header: false,
                checked: checked.contains(&file.key()),
                partial: false,
                group: group_no,
                title: file.rel.clone().into(),
                path: file.rel.clone().into(),
                size: file
                    .bytes
                    .map(hash_size_text)
                    .unwrap_or_else(|| "—".into())
                    .into(),
                mtime: hashscan::fmt_time((file.mtime > 0.0).then_some(file.mtime)).into(),
                dir: file
                    .full
                    .parent()
                    .map(|path| path.to_string_lossy().to_string())
                    .unwrap_or_default()
                    .into(),
                detail: "".into(),
            });
            slots.push(Some(file.clone()));
        }
        group_no += 1;
        start = end;
    }
    (rows, slots)
}

fn hash_dup_summary(data: &HashDupView) -> String {
    let mut reclaim = 0u64;
    for (index, meta) in data.metas.iter().enumerate() {
        let count = data
            .entries
            .iter()
            .filter(|entry| entry.group == index)
            .count() as u64;
        if let Some(size) = meta.size {
            reclaim = reclaim.saturating_add(size.saturating_mul(count.saturating_sub(1)));
        }
    }
    let files = data.entries.len();
    let mut text = format!(
        "共 {} 组重复 · {} 个文件 · 估算可回收 {}",
        data.metas.len(),
        files,
        hash_size_text(reclaim)
    );
    if data.truncated {
        text.push_str(&format!("（结果过多，仅显示前 {files} 个文件）"));
    }
    text
}

/// 重画对话框：行由「数据 + 勾选集合」重算，删除 / 移动后也能直接刷新。
fn refresh_hash_dup_dialog(ui: &AppWindow) {
    let (rows, slots, selected, bytes, summary) = {
        let guard = HASH_DUP_DATA.lock().unwrap();
        let Some(data) = guard.as_ref() else { return };
        let checked = HASH_DUP_CHECKED.lock().unwrap();
        let (rows, slots) = compose_hash_dup_rows(&data.metas, &data.entries, &checked);
        let selected = slots
            .iter()
            .flatten()
            .filter(|entry| checked.contains(&entry.key()))
            .count();
        let bytes = slots
            .iter()
            .flatten()
            .filter(|entry| checked.contains(&entry.key()))
            .filter_map(|entry| entry.bytes)
            .fold(0u64, |sum, value| sum.saturating_add(value));
        (rows, slots, selected, bytes, hash_dup_summary(data))
    };
    *HASH_DUP_SLOTS.lock().unwrap() = slots;
    ui.set_hash_dup_rows(ModelRc::new(VecModel::from(rows)));
    ui.set_hash_dup_summary(summary.into());
    ui.set_hash_dup_selected_count(selected as i32);
    ui.set_hash_dup_selection_text(
        format!("已选 {selected} 个文件 · {}", hash_size_text(bytes)).into(),
    );
}

fn hash_dup_path_at(index: i32) -> String {
    HASH_DUP_SLOTS
        .lock()
        .unwrap()
        .get(index.max(0) as usize)
        .and_then(|slot| slot.as_ref())
        .map(|entry| entry.full.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn open_hash_duplicates(ui: &AppWindow, view: HashDupView) {
    HASH_DUP_CHECKED.lock().unwrap().clear();
    HASH_DUP_MANUAL.store(false, Ordering::SeqCst);
    HASH_DUP_BUSY.store(false, Ordering::SeqCst);
    ui.set_hash_dup_manual(false);
    ui.set_hash_dup_busy(false);
    ui.set_hash_dup_root(view.root_label.clone().into());
    *HASH_DUP_DATA.lock().unwrap() = Some(view);
    refresh_hash_dup_dialog(ui);
    ui.set_hash_dup_open(true);
}

/// 分组区间：entries 按 group 连续排列，返回 (组下标, 起..止)。
fn hash_dup_group_ranges(entries: &[HashDupEntry]) -> Vec<(usize, std::ops::Range<usize>)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    while start < entries.len() {
        let group = entries[start].group;
        let mut end = start + 1;
        while end < entries.len() && entries[end].group == group {
            end += 1;
        }
        ranges.push((group, start..end));
        start = end;
    }
    ranges
}

/// 勾选后要处理的文件，按列表顺序返回。
fn hash_dup_selected_entries() -> Vec<HashDupEntry> {
    let guard = HASH_DUP_DATA.lock().unwrap();
    let Some(data) = guard.as_ref() else {
        return Vec::new();
    };
    let checked = HASH_DUP_CHECKED.lock().unwrap();
    data.entries
        .iter()
        .filter(|entry| checked.contains(&entry.key()))
        .cloned()
        .collect()
}

/// 选中项合计字节数。
fn hash_dup_selected_bytes(entries: &[HashDupEntry]) -> u64 {
    entries
        .iter()
        .filter_map(|entry| entry.bytes)
        .fold(0u64, |sum, value| sum.saturating_add(value))
}

/// 选择命令的纯计算部分（便于单测）：
/// 0 除最长路径 1 除最短路径 2 除最大大小 3 除最小大小 4 除最新 5 除最旧
/// 6 反转本组 7 反转全部 8 全选 9 取消全选
fn hash_dup_selection_after(
    entries: &[HashDupEntry],
    current: &HashSet<String>,
    command: i32,
    group: usize,
) -> HashSet<String> {
    let mut next = current.clone();
    match command {
        0..=5 => {
            // 每组留一项（最长/最短路径、最大/最小、最新/最旧），其余全勾上。
            for (_, range) in hash_dup_group_ranges(entries) {
                let mut pick = range.start;
                for index in range.clone() {
                    let candidate = &entries[index];
                    let kept = &entries[pick];
                    let better = match command {
                        0 => candidate.path_len() > kept.path_len(),
                        1 => candidate.path_len() < kept.path_len(),
                        2 => candidate.bytes.unwrap_or(0) > kept.bytes.unwrap_or(0),
                        3 => candidate.bytes.unwrap_or(0) < kept.bytes.unwrap_or(0),
                        4 => candidate.mtime > kept.mtime,
                        5 => candidate.mtime < kept.mtime,
                        _ => false,
                    };
                    if better {
                        pick = index;
                    }
                }
                for index in range {
                    let key = entries[index].key();
                    if index == pick {
                        next.remove(&key);
                    } else {
                        next.insert(key);
                    }
                }
            }
        }
        6 => {
            for entry in entries {
                if entry.group != group {
                    continue;
                }
                let key = entry.key();
                if !next.remove(&key) {
                    next.insert(key);
                }
            }
        }
        7 => {
            for entry in entries {
                let key = entry.key();
                if !next.remove(&key) {
                    next.insert(key);
                }
            }
        }
        8 => {
            for entry in entries {
                next.insert(entry.key());
            }
        }
        9 => next.clear(),
        _ => {}
    }
    next
}

fn hash_dup_apply_select(ui: &AppWindow, command: i32, group: i32) {
    if command == 10 {
        let manual = !HASH_DUP_MANUAL.load(Ordering::SeqCst);
        HASH_DUP_MANUAL.store(manual, Ordering::SeqCst);
        ui.set_hash_dup_manual(manual);
        ui.set_tool_status(
            if manual {
                "自定义选择：单击列表行即可勾选 / 取消该文件。"
            } else {
                "已退出自定义选择：改用左侧勾选框选择文件。"
            }
            .into(),
        );
        return;
    }
    let next = {
        let guard = HASH_DUP_DATA.lock().unwrap();
        let Some(data) = guard.as_ref() else { return };
        let group = group.max(0) as usize;
        if command == 6 && !data.entries.iter().any(|entry| entry.group == group) {
            drop(guard);
            ui.set_tool_status("这一组没有可反转的文件。".into());
            return;
        }
        let current = HASH_DUP_CHECKED.lock().unwrap().clone();
        hash_dup_selection_after(&data.entries, &current, command, group)
    };
    *HASH_DUP_CHECKED.lock().unwrap() = next;
    refresh_hash_dup_dialog(ui);
}

fn hash_dup_toggle_row(ui: &AppWindow, index: i32) {
    {
        let slots = HASH_DUP_SLOTS.lock().unwrap();
        let Some(Some(entry)) = slots.get(index.max(0) as usize) else {
            return;
        };
        let key = entry.key();
        let mut checked = HASH_DUP_CHECKED.lock().unwrap();
        if !checked.remove(&key) {
            checked.insert(key);
        }
    }
    refresh_hash_dup_dialog(ui);
}

fn hash_dup_toggle_group(ui: &AppWindow, index: i32) {
    let Some(row) = ui
        .get_hash_dup_rows()
        .row_data(index.max(0) as usize)
        else {
        return;
    };
    if !row.header {
        return;
    }
    let group = row.group.max(0) as usize;
    // 组头已全选时点一下取消整组；部分勾选时点一下补齐整组。
    let turn_off = row.checked;
    {
        let guard = HASH_DUP_DATA.lock().unwrap();
        let Some(data) = guard.as_ref() else { return };
        let mut checked = HASH_DUP_CHECKED.lock().unwrap();
        for entry in &data.entries {
            if entry.group != group {
                continue;
            }
            let key = entry.key();
            if turn_off {
                checked.remove(&key);
            } else {
                checked.insert(key);
            }
        }
    }
    refresh_hash_dup_dialog(ui);
}

/// 目标目录里的一级子目录名：把盘符 / UNC 主机名里的非法字符换掉。
fn hash_dup_safe_component(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if matches!(ch, ':' | '\\' | '/' | '*' | '?' | '"' | '<' | '>' | '|') {
            out.push('_');
        } else if ch != '\0' {
            out.push(ch);
        }
    }
    let trimmed = out.trim_matches(|ch| ch == '_' || ch == '.').to_string();
    if trimmed.is_empty() {
        "root".to_string()
    } else {
        trimmed
    }
}

/// 移动目标：`<目标>\<盘符或共享名>\<原相对目录>\<文件名>`。
/// 保留原层级，避免不同目录下的同名副本在目标里互相覆盖。
fn hash_dup_move_target(dest: &Path, entry: &HashDupEntry) -> PathBuf {
    let disk = entry
        .full
        .components()
        .next()
        .map(|part| part.as_os_str().to_string_lossy().to_string())
        .unwrap_or_default();
    let normalized = entry.rel.replace('\\', "/");
    let rel = Path::new(&normalized);
    let mut target = dest.join(hash_dup_safe_component(&disk));
    if let Some(parent) = rel.parent() {
        if !parent.as_os_str().is_empty() {
            target = target.join(parent);
        }
    }
    let name = rel
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .or_else(|| {
            entry
                .full
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
        })
        .unwrap_or_else(|| "file".to_string());
    target.join(name)
}

fn hash_dup_same_volume(left: &Path, right: &Path) -> bool {
    let root = |path: &Path| {
        path.components()
            .next()
            .map(|part| part.as_os_str().to_string_lossy().to_uppercase())
            .unwrap_or_default()
    };
    let left = root(left);
    !left.is_empty() && left == root(right)
}

/// 把 target 换成指向 source 的硬链接 / 软链接：先改名备份，链接成功后再删备份；
/// 链接失败就把备份改回去，保证原文件名不会凭空消失。
fn hash_dup_replace_with_link(hard: bool, source: &Path, target: &Path) -> Result<(), String> {
    if !fsops::path_exists(source) {
        return Err(format!("链接源不存在：{}", source.display()));
    }
    if !fsops::path_exists(target) {
        return Err(format!("目标文件不存在：{}", target.display()));
    }
    if hard && !hash_dup_same_volume(source, target) {
        return Err(format!(
            "硬链接要求同一磁盘：{} ↔ {}",
            source.display(),
            target.display()
        ));
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let name = target
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let backup = target.with_file_name(format!(".ftdup-bak-{nanos:x}-{name}"));
    fsops::rename_light(target, &backup).map_err(|error| format!("改名到备份失败：{error}"))?;
    let linked = if hard {
        fs::hard_link(source, target).map_err(|error| format!("创建硬链接失败：{error}"))
    } else {
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(source, target)
                .map_err(|error| format!("创建软链接失败（需开发者模式或管理员权限）：{error}"))
        }
        #[cfg(not(windows))]
        {
            std::os::unix::fs::symlink(source, target)
                .map_err(|error| format!("创建软链接失败：{error}"))
        }
    };
    match linked {
        Ok(()) => {
            if let Err(error) = fs::remove_file(&backup) {
                return Err(format!(
                    "链接已建立，但备份文件删除失败，请手动清理：{}：{error}",
                    backup.display()
                ));
            }
            Ok(())
        }
        Err(error) => {
            let _ = fsops::rename_light(&backup, target);
            Err(error)
        }
    }
}

/// 从对话框数据里移除已处理的文件；组内不足两个文件时整组收起并重排下标。
fn hash_dup_drop_entries(keys: &HashSet<String>) {
    let mut guard = HASH_DUP_DATA.lock().unwrap();
    let Some(data) = guard.as_mut() else { return };
    data.entries.retain(|entry| !keys.contains(&entry.key()));

    let mut order: Vec<usize> = data.entries.iter().map(|entry| entry.group).collect();
    order.sort_unstable();
    order.dedup();
    let mut kept: Vec<usize> = Vec::new();
    for group in order {
        let count = data
            .entries
            .iter()
            .filter(|entry| entry.group == group)
            .count();
        if count >= 2 {
            kept.push(group);
        }
    }
    let mut remap: HashMap<usize, usize> = HashMap::new();
    let mut metas = Vec::new();
    for (new_index, old) in kept.iter().enumerate() {
        remap.insert(*old, new_index);
        metas.push(data.metas[*old].clone());
    }
    data.entries.retain(|entry| remap.contains_key(&entry.group));
    for entry in data.entries.iter_mut() {
        entry.group = remap[&entry.group];
    }
    data.metas = metas;
    data.truncated = false;
    let alive: HashSet<String> = data.entries.iter().map(|entry| entry.key()).collect();
    drop(guard);
    HASH_DUP_CHECKED.lock().unwrap().retain(|key| alive.contains(key));
}

fn hash_dup_clear_checks(keys: &HashSet<String>) {
    let mut checked = HASH_DUP_CHECKED.lock().unwrap();
    for key in keys {
        checked.remove(key);
    }
}

/// 批量操作收尾：刷新列表 + 统一的结果弹窗（失败明细最多列 20 条）。
fn finish_hash_dup_batch(
    ui: &AppWindow,
    title: &str,
    verb: &str,
    success: usize,
    errors: Vec<String>,
    removed: Vec<PathBuf>,
) {
    if !removed.is_empty() {
        let keys: HashSet<String> = removed
            .iter()
            .map(|path| path.to_string_lossy().to_lowercase())
            .collect();
        hash_dup_drop_entries(&keys);
    }
    refresh_hash_dup_dialog(ui);

    let mut message = format!("{verb} {success} 个文件");
    if !errors.is_empty() {
        message.push_str(&format!("；失败 {} 个", errors.len()));
    }
    ui.set_tool_status(message.clone().into());
    let mut body = message;
    if !errors.is_empty() {
        body.push_str("\n\n失败明细（前 20 条）：\n");
        for error in errors.iter().take(20) {
            body.push_str(error);
            body.push('\n');
        }
    }
    hash_dup_notice(
        ui,
        if errors.is_empty() { 1 } else { 2 },
        title,
        &body,
        "知道了",
        false,
        None,
    );
}

fn execute_hash_dup_move(weak: &slint::Weak<AppWindow>, pairs: Vec<(PathBuf, PathBuf)>) {
    if let Some(ui) = weak.upgrade() {
        HASH_DUP_BUSY.store(true, Ordering::SeqCst);
        ui.set_hash_dup_busy(true);
        ui.set_tool_status(format!("正在移动 {} 个文件…", pairs.len()).into());
    }
    let weak = weak.clone();
    std::thread::spawn(move || {
        let mut removed = Vec::new();
        let mut errors = Vec::new();
        for (source, target) in &pairs {
            match fsops::move_duplicate_file(source, target) {
                Ok(_) => removed.push(source.clone()),
                Err(error) => errors.push(format!("{}：{error}", source.display())),
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            HASH_DUP_BUSY.store(false, Ordering::SeqCst);
            ui.set_hash_dup_busy(false);
            let count = removed.len();
            finish_hash_dup_batch(&ui, "移动重复文件", "已移动", count, errors, removed);
        });
    });
}

fn execute_hash_dup_delete(weak: &slint::Weak<AppWindow>, paths: Vec<PathBuf>) {
    if let Some(ui) = weak.upgrade() {
        HASH_DUP_BUSY.store(true, Ordering::SeqCst);
        ui.set_hash_dup_busy(true);
        ui.set_tool_status(format!("正在删除 {} 个文件…", paths.len()).into());
    }
    let weak = weak.clone();
    std::thread::spawn(move || {
        let mut removed = Vec::new();
        let mut errors = Vec::new();
        for path in &paths {
            match fs::remove_file(path) {
                Ok(()) => removed.push(path.clone()),
                Err(error) => errors.push(format!("{}：{error}", path.display())),
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            HASH_DUP_BUSY.store(false, Ordering::SeqCst);
            ui.set_hash_dup_busy(false);
            let count = removed.len();
            finish_hash_dup_batch(&ui, "永久删除", "已删除", count, errors, removed);
        });
    });
}

fn execute_hash_dup_recycle(weak: &slint::Weak<AppWindow>, paths: Vec<PathBuf>) {
    if let Some(ui) = weak.upgrade() {
        HASH_DUP_BUSY.store(true, Ordering::SeqCst);
        ui.set_hash_dup_busy(true);
        ui.set_tool_status(format!("正在移入回收站：{} 个文件…", paths.len()).into());
    }
    let weak = weak.clone();
    std::thread::spawn(move || {
        let result = fsops::recycle_paths(&paths);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            HASH_DUP_BUSY.store(false, Ordering::SeqCst);
            ui.set_hash_dup_busy(false);
            match result {
                Ok(count) => {
                    finish_hash_dup_batch(&ui, "移入回收站", "已移入回收站", count, Vec::new(), paths);
                }
                Err(error) => {
                    ui.set_tool_status(format!("移入回收站失败：{error}").into());
                    post_dialog(DialogKind::Error, "移入回收站失败", &error, false, "知道了");
                }
            }
        });
    });
}

fn execute_hash_dup_link(
    weak: &slint::Weak<AppWindow>,
    hard: bool,
    items: Vec<(PathBuf, PathBuf)>,
) {
    let label = if hard { "硬链接" } else { "软链接" };
    if let Some(ui) = weak.upgrade() {
        HASH_DUP_BUSY.store(true, Ordering::SeqCst);
        ui.set_hash_dup_busy(true);
        ui.set_tool_status(format!("正在替换为{label}：{} 个文件…", items.len()).into());
    }
    let weak = weak.clone();
    std::thread::spawn(move || {
        let mut linked = Vec::new();
        let mut errors = Vec::new();
        for (source, target) in &items {
            match hash_dup_replace_with_link(hard, source, target) {
                Ok(()) => linked.push(target.clone()),
                Err(error) => errors.push(format!("{}：{error}", target.display())),
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            HASH_DUP_BUSY.store(false, Ordering::SeqCst);
            ui.set_hash_dup_busy(false);
            if !linked.is_empty() {
                let keys: HashSet<String> = linked
                    .iter()
                    .map(|path| path.to_string_lossy().to_lowercase())
                    .collect();
                hash_dup_clear_checks(&keys);
            }
            let count = linked.len();
            let title = if hard { "替换为硬链接" } else { "替换为软链接" };
            let verb = if hard { "已替换为硬链接" } else { "已替换为软链接" };
            finish_hash_dup_batch(&ui, title, verb, count, errors, Vec::new());
        });
    });
}

fn hash_dup_request_action(ui: &AppWindow, kind: i32) {
    if HASH_DUP_BUSY.load(Ordering::SeqCst) {
        return;
    }
    let selected = hash_dup_selected_entries();
    if selected.is_empty() {
        hash_dup_notice(
            ui,
            2,
            "没有选中的文件",
            "请先勾选要处理的副本：可以点左侧勾选框，或在右键菜单里用「选择除…外的所有项」批量勾选。",
            "知道了",
            false,
            None,
        );
        return;
    }
    let bytes = hash_dup_selected_bytes(&selected);
    match kind {
        20 => {
            let Some(dest) = rfd::FileDialog::new()
                .set_title("选择重复文件的移动目标")
                .pick_folder()
            else {
                return;
            };
            let pairs: Vec<(PathBuf, PathBuf)> = selected
                .iter()
                .map(|entry| (entry.full.clone(), hash_dup_move_target(&dest, entry)))
                .collect();
            let sample = pairs
                .first()
                .map(|(_, target)| target.to_string_lossy().to_string())
                .unwrap_or_default();
            let message = format!(
                "将把 {} 个文件（{}）移动到：\n{}\n\n落盘结构：目标目录\\盘符\\原相对目录\\文件名，例如：\n{}\n\n同名文件自动加 _1 后缀，不覆盖已有文件。",
                pairs.len(),
                hash_size_text(bytes),
                dest.display(),
                sample
            );
            hash_dup_notice(
                ui,
                4,
                "移动重复文件",
                &message,
                "确认执行",
                true,
                Some(PendingAction::HashDupMove(pairs)),
            );
        }
        21 => {
            let paths: Vec<PathBuf> = selected.iter().map(|entry| entry.full.clone()).collect();
            let message = format!(
                "将永久删除 {} 个文件（{}）。\n\n不进回收站，删除后无法恢复。\n\n确认删除？",
                paths.len(),
                hash_size_text(bytes)
            );
            hash_dup_notice(
                ui,
                3,
                "永久删除",
                &message,
                "永久删除",
                true,
                Some(PendingAction::HashDupDelete(paths)),
            );
        }
        22 => {
            let paths: Vec<PathBuf> = selected.iter().map(|entry| entry.full.clone()).collect();
            let disabled = fsops::recycle_disabled_roots(&paths);
            if !disabled.is_empty() {
                let message = format!(
                    "以下磁盘已关闭回收站：{}。继续操作会永久删除文件，已取消。请改用「移动」或「删除」。",
                    disabled.join("、")
                );
                ui.set_tool_status("该磁盘已关闭回收站，已取消".into());
                hash_dup_notice(ui, 3, "已取消", &message, "知道了", false, None);
                return;
            }
            let message = format!(
                "将把 {} 个文件（{}）移入回收站。\n\n移入后仍可从回收站恢复。",
                paths.len(),
                hash_size_text(bytes)
            );
            hash_dup_notice(
                ui,
                4,
                "移入回收站",
                &message,
                "移入回收站",
                true,
                Some(PendingAction::HashDupRecycle(paths)),
            );
        }
        23 | 24 => {
            let hard = kind == 23;
            let label = if hard { "硬链接" } else { "软链接" };
            let mut items: Vec<(PathBuf, PathBuf)> = Vec::new();
            let mut skipped_groups = 0usize;
            {
                let guard = HASH_DUP_DATA.lock().unwrap();
                let Some(data) = guard.as_ref() else { return };
                let checked = HASH_DUP_CHECKED.lock().unwrap();
                for (_, range) in hash_dup_group_ranges(&data.entries) {
                    // 每组保留第一个未勾选的文件当链接源。
                    let kept = range
                        .clone()
                        .find(|index| !checked.contains(&data.entries[*index].key()));
                    let Some(kept) = kept else {
                        skipped_groups += 1;
                        continue;
                    };
                    let source = data.entries[kept].full.clone();
                    for index in range {
                        if checked.contains(&data.entries[index].key()) {
                            items.push((source.clone(), data.entries[index].full.clone()));
                        }
                    }
                }
            }
            if items.is_empty() {
                let title = format!("无法建立{label}");
                hash_dup_notice(
                    ui,
                    2,
                    &title,
                    "每个重复组都要保留一个未勾选的文件作为链接源。当前勾选把整组都选上了，请先取消其中一个。",
                    "知道了",
                    false,
                    None,
                );
                return;
            }
            let mut message = format!(
                "将把 {} 个文件替换为指向同组保留文件的{label}。\n\n每组保留第一个未勾选的文件作为链接源，共涉及 {} 个源文件。",
                items.len(),
                items
                    .iter()
                    .map(|(source, _)| source.to_string_lossy().to_lowercase())
                    .collect::<HashSet<_>>()
                    .len()
            );
            if skipped_groups > 0 {
                message.push_str(&format!(
                    "\n\n有 {skipped_groups} 个组整组都被勾选，没有可保留的源文件，将跳过。"
                ));
            }
            message.push_str(if hard {
                "\n\n硬链接不占额外空间，但要求源与目标在同一磁盘的 NTFS 卷；删除任一链接不影响另一份。"
            } else {
                "\n\n软链接只是指向源文件的快捷引用，源文件被删除后链接会失效；创建软链接需要开发者模式或管理员权限。"
            });
            let action = PendingAction::HashDupLink { hard, items };
            hash_dup_notice(
                ui,
                4,
                &format!("替换为{label}"),
                &message,
                "确认执行",
                true,
                Some(action),
            );
        }
        _ => {}
    }
}

fn hash_visible_relative(ui: &AppWindow, index: i32) -> Option<String> {
    ui.get_hash_rows()
        .iter()
        .nth(index.max(0) as usize)
        .map(|row| row.rel.to_string())
}

fn hash_source_root(ui: &AppWindow) -> Option<PathBuf> {
    raw_path(&ui.get_tool_source().to_string())
}

/// 新一轮扫描开始时清空搜索结果与筛选条件，避免上一轮的过滤条件把新结果藏起来。
fn reset_hash_search_state(ui: &AppWindow) {
    ui.set_hash_search("".into());
    ui.set_hash_search_kind(0);
    ui.set_hash_search_scope(0);
    ui.set_hash_include_missing(true);
    ui.set_hash_filter(0);
    clear_hash_multi_view();
    ui.set_hash_multi_view(false);
    ui.set_hash_page(1);
}

fn start_hash_scan(weak: &slint::Weak<AppWindow>, fill_only: bool) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_tool_running() {
        hash_trace(&ui, 1, "[结果] 开始扫描：跳过（当前有任务运行）");
        return;
    }
    // 页面刚进来时可能还有一个「查看目录」后台读库任务；开始扫描后它绝不能再回写。
    HASH_VIEW_GEN.fetch_add(1, Ordering::SeqCst);
    HASH_SEARCH_GEN.fetch_add(1, Ordering::SeqCst);
    let Some(source) = hash_source_root(&ui) else {
        hash_trace(&ui, 2, "[结果] 开始扫描：失败（扫描根目录为空）");
        show_error("请填写有效的扫描根目录！");
        return;
    };
    if !source.is_dir() {
        hash_trace(
            &ui,
            2,
            format!("[结果] 开始扫描：失败（目录不存在）｜输入={}", source.display()),
        );
        show_error("扫描根目录不存在或不是目录！");
        return;
    }
    let mut db = hash_db_path(&source);
    if db.is_dir() {
        db = db.join("filehash.db");
    }
    let mode = if fill_only {
        hashscan::Mode::Full
    } else {
        hashscan::Mode::from_index(i64::from(ui.get_tool_select()))
    };
    if mode == hashscan::Mode::Sample && !db.is_file() {
        hash_trace(
            &ui,
            2,
            format!(
                "[结果] 开始扫描：失败（库内抽查缺少数据库）｜目录={}｜库={}",
                source.display(),
                db.display()
            ),
        );
        let message = format!(
            "{}\n「库内抽查」不遍历目录，只校验库里已经算过哈希的记录。\n这个目录还没有\nfilehash.db，先跑一次「完整建档」把哈希建起来，再来抽查。",
            db.display()
        );
        post_dialog_ex(
            DialogKind::Info,
            "库内抽查",
            &message,
            false,
            "确定",
            "",
            false,
            "",
            72,
        );
        return;
    }
    // 以本次进程内用户选择为准，避免页面重建或默认值把低速扫描重新勾上。
    let slow = HASH_SLOW_SCAN.load(Ordering::SeqCst);
    if ui.get_hash_slow_scan() != slow {
        ui.set_hash_slow_scan(slow);
    }
    let options = hashscan::Options {
        source: source.clone(),
        db: db.clone(),
        mode,
        recursive: true,
        sample_percent: ui.get_tool_number().clamp(1, 100) as usize,
        slow,
    };
    // 只要开始扫描，就把当前目录登记进「管理扫描目录」；首次建档 / 只读预检
    // 时库可能还不存在，也先登记，管理弹窗会显示「缺库」，后续建库后自动恢复。
    // 「待补哈希」是整表聚合，放到扫描线程里算，UI 先显示“统计中”。
    let db_for_rows = db.clone();
    HASH_SELECTED.lock().unwrap().clear();
    HASH_PENDING_WRITE.store(false, Ordering::SeqCst);
    HASH_RESULT_STATE.store(0, Ordering::SeqCst);
    ui.set_hash_rows_writable(false);
    // 新一轮扫描先清空搜索词、筛选和跨库视图，避免旧条件把新结果挡住。
    reset_hash_search_state(&ui);
    // 新一轮扫描先清掉上一轮结果，避免表格里留着旧数据、
    // 看起来像是本次扫描的实时结果。
    clear_hash_rows_async();
    refresh_hash_rows(&ui);
    ui.set_tool_output(db.to_string_lossy().to_string().into());
    ui.set_tool_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    hash_trace(
        &ui,
        0,
        format!(
            "[操作] {}｜输入={}｜库={}｜模式={}｜递归={}｜抽样={}%｜慢速={}｜待补=统计中",
            if fill_only { "补全哈希" } else { "开始扫描" },
            source.display(),
            db.display(),
            if fill_only { "补全哈希" } else { mode.name() },
            true,
            ui.get_tool_number().clamp(1, 100),
            slow
        ),
    );
    ui.set_tool_running(true);
    ui.set_tool_progress(0);
    ui.set_tool_progress_text(if fill_only {
        "正在统计待补哈希…".into()
    } else {
        "0%".into()
    });
    ui.set_hash_scan_summary("".into());
    ui.set_hash_fill_mode(fill_only);
    ui.set_tool_status(format!("正在{}：{}", if fill_only { "补全哈希" } else { "扫描" }, source.display()).into());
    // 从这里开始属于一次新的哈希会话：即使扫描中切走，回来也按这套参数和结果恢复。
    new_hash_session(&ui);

    hashscan::clear_cancel();
    let worker = weak.clone();
    let root_source = source.clone();
    let root_db = db.clone();
    let root_mode = mode.name();
    std::thread::spawn(move || {
        // 登记扫描目录要读库统计；大库 / 网络盘上这一步可能在 UI 线程卡住
        // 好几秒，放到扫描线程做，窗口先保持可响应。管理弹窗每次打开都会
        // 重新刷新，不需要在扫描线程里回写整张列表。
        upsert_hash_root(&root_source, &root_db, Some(root_mode), false);
        let fill_stats = if fill_only {
            let info = hashscan::db_info(&root_db);
            (info.records, info.unhashed)
        } else {
            (0usize, 0usize)
        };
        if fill_only {
            let weak = worker.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_tool_progress_text(
                        format!("未算 {}/{}", fill_stats.1, fill_stats.0).into(),
                    );
                }
            });
        }
        let mut scan_log = ScanLog::new(worker.clone());
        let started = std::time::Instant::now();
        let mut progress = hash_progress_reporter(
            worker.clone(),
            "文件",
            if fill_only { Some(fill_stats.0) } else { None },
        );
        let result = if fill_only {
            hashscan::fill_missing_with_progress(
                &db,
                &source,
                &mut |message, level| scan_log.push(message, level),
                &mut progress,
                options.slow,
            )
        } else {
            hashscan::run_with_progress(
                options,
                &mut |message, level| scan_log.push(message, level),
                &mut progress,
            )
        };
        match result {
            Ok(summary) => {
                let was_cancelled = summary.cancelled;
                let check_mode = !fill_only
                    && matches!(
                        mode,
                        hashscan::Mode::Precheck | hashscan::Mode::Verify | hashscan::Mode::Sample
                    );
                let build_mode = !fill_only
                    && matches!(mode, hashscan::Mode::Quick | hashscan::Mode::Full);
                let detail = if fill_only {
                    format!("补全 {} 条", summary.filled)
                } else if build_mode {
                    format!(
                        "新增 {} 条｜变更 {} 条｜补哈希 {} 条｜缺失 {} 条｜恢复 {} 条",
                        summary.new,
                        summary.changed,
                        summary.filled,
                        summary.missing,
                        summary.restored
                    )
                } else {
                    format!(
                        "差异 {} 条（新增 {}｜变更 {}｜补哈希 {}｜缺失 {}）",
                        summary.new
                            + summary.changed
                            + summary.missing
                            + summary.restored
                            + summary.filled,
                        summary.new + summary.restored,
                        summary.changed,
                        summary.filled,
                        summary.missing
                    )
                };
                let text = if was_cancelled {
                    format!(
                        "已停止：已处理 {} / {} 个文件｜{}｜失败 {} 条",
                        summary.processed, summary.files, detail, summary.errors
                    )
                } else {
                    format!("完成：{}｜失败 {} 条", detail, summary.errors)
                };
                scan_log.push(
                    format!("{text}；耗时 {:.2} 秒", started.elapsed().as_secs_f64()),
                    1,
                );
                hash_trace_weak(
                    &worker,
                    0,
                    format!(
                        "[结果] {}：{}｜输入={}｜库={}｜耗时 {:.2} 秒",
                        if fill_only { "补全哈希" } else { "开始扫描" },
                        text,
                        source.display(),
                        db_for_rows.display(),
                        started.elapsed().as_secs_f64()
                    ),
                );
                // 列表只保留“数据库 vs 本地”的差异项；一致的文件不显示。
                // 改库模式（快速建档/完整建档）已经把差异写进库，结果只供回看，
                // 不能再勾选写回；只读检查（预检/完整检查/库内抽查）才可分批写回。
                let mut rows = summary.rows;
                rows.retain(|row| row.kind != hashscan::DiffKind::Same);
                if build_mode {
                    for row in rows.iter_mut() {
                        if row.note.is_empty() {
                            row.note = if was_cancelled {
                                "已直接写库（扫描已停止）".into()
                            } else {
                                "已直接写库（本次结果仅查看）".into()
                            };
                        }
                    }
                } else if fill_only {
                    for row in rows.iter_mut() {
                        if row.note.is_empty() {
                            row.note = if was_cancelled {
                                "已补哈希（扫描已停止）".into()
                            } else {
                                "已补哈希（本次结果仅查看）".into()
                            };
                        }
                    }
                }
                let row_count = rows.len();
                hash_sort_rows(&mut rows);
                clear_hash_multi_view();
                *HASH_ROWS.lock().unwrap() = rows;
                HASH_RESULT_STATE.store(if check_mode { 1 } else { 2 }, Ordering::SeqCst);
                HASH_PENDING_WRITE.store(check_mode && row_count > 0, Ordering::SeqCst);
                // 扫描结束（包括中途停止且已生成库）都登记进「管理扫描目录」，
                // 重复扫描会移到列表最前；首次建档在库生成后由这次调用补登记。
                upsert_hash_root(
                    &source,
                    &db_for_rows,
                    if fill_only { Some("补全哈希") } else { Some(mode.name()) },
                    true,
                );
                let total_rows = row_count;
                // 只有「补哈希」没有「变更」时，把筛选自动切到补哈希页签：
                // 否则用户会停在空的「变更」标签上，误以为这次扫描什么都没发现。
                let only_filled = !was_cancelled && summary.changed == 0 && summary.filled > 0;
                scan_log.flush();
                let ui_worker = worker.clone();
                let text_for_ui = text.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_worker.upgrade() {
                        // 用户在扫描中手动切过筛选就不抢他的选择。
                        if only_filled && ui.get_hash_filter() == 0 {
                            ui.set_hash_filter(4);
                        }
                        ui.set_hash_page(1);
                        refresh_hash_rows(&ui);
                        refresh_hash_info(&ui);
                        ui.set_hash_scan_summary(text_for_ui.clone().into());
                        ui.set_tool_status(text_for_ui.into());
                        if !was_cancelled {
                            ui.set_tool_progress(100);
                            ui.set_tool_progress_text(
                                if fill_only {
                                    format!("未算 0/{}", fill_stats.0)
                                } else {
                                    format!("{total_rows} 条")
                                }
                                .into(),
                            );
                        }
                        ui.set_tool_running(false);
                        update_hash_session_from_ui(&ui);
                        if !was_cancelled && ui.get_hash_done_sound() {
                            play_done_sound();
                        }
                    }
                });
            }
            Err(error) => {
                scan_log.push(format!("处理失败：{error}"), 2);
                hash_trace_weak(
                    &worker,
                    2,
                    format!(
                        "[结果] {}：失败｜输入={}｜库={}｜错误={}",
                        if fill_only { "补全哈希" } else { "开始扫描" },
                        source.display(),
                        db_for_rows.display(),
                        error
                    ),
                );
                // 出错也登记（库若已存在）：只更新统计，不刷新「最后扫描 / 模式」。
                upsert_hash_root(&source, &db_for_rows, None, false);
                let _ = hashscan::append_history(
                    &db_for_rows,
                    "scan",
                    "error",
                    0,
                    0,
                    0,
                    0,
                    0,
                    1,
                    &format!("处理失败：{error}"),
                );
                let ui_worker = worker.clone();
                let message = error.clone();
                scan_log.flush();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_worker.upgrade() {
                        ui.set_tool_running(false);
                        ui.set_tool_status(format!("处理失败：{message}").into());
                        update_hash_session_from_ui(&ui);
                        show_error(&message);
                    }
                });
            }
        }
    });
}

fn load_hash_view(ui: &AppWindow) {
    load_hash_view_ex(ui, true);
}

/// `announce = false` 用于切到第 20 页时的静默预热：不写「查看目录」操作日志，
/// 库不存在时也不弹窗，只把表格清空并在状态栏提示。
fn load_hash_view_ex(ui: &AppWindow, announce: bool) {
    // 用户主动“查看目录”是一次新的库视图，不能被上一次扫描会话接管。
    // 切页预热（announce=false）不能清会话，否则刚完成的扫描会被自己清掉。
    if announce {
        clear_hash_session();
    }
    let Some(source) = hash_source_root(ui) else {
        if announce {
            hash_trace(ui, 2, "[结果] 查看目录：失败（扫描根目录为空）");
            show_error("请先填写扫描根目录或数据库文件。");
        }
        return;
    };
    clear_hash_multi_view();
    let generation = HASH_VIEW_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let source_key = hash_path_key(&source);
    if announce {
        hash_trace(
            ui,
            0,
            format!("[操作] 查看目录｜输入={}", source.display()),
        );
    }
    ui.set_tool_progress(0);
    ui.set_tool_progress_text("正在读取数据库…".into());
    ui.set_tool_status("正在读取数据库，请稍候…".into());
    ui.set_hash_scan_summary("正在读取数据库…".into());

    // 路径归一化、is_file 和整库读取全部放后台：百万条库在 UI 线程要 4 秒左右，
    // 网络盘 / 断开的映射盘上任何一次同步 stat 都可能直接把窗口拖到「无响应」。
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let db = hash_db_path(&source);
        let plain = hash_plain_path(&fs::canonicalize(&source).unwrap_or_else(|_| source.clone()));
        if !db.is_file() {
            let _ = slint::invoke_from_event_loop(move || {
                if generation != HASH_VIEW_GEN.load(Ordering::SeqCst) {
                    return;
                }
                let Some(ui) = weak.upgrade() else { return; };
                let current_source = raw_path(&ui.get_tool_source().to_string()).unwrap_or_default();
                if hash_path_key(&current_source) != source_key {
                    return;
                }
                hash_trace(
                    &ui,
                    1,
                    format!(
                        "[结果] 查看目录：当前目录没有数据库｜输入={}｜归一化={}｜库={}",
                        source.display(),
                        plain.display(),
                        db.display()
                    ),
                );
                // 查看的是“当前库”，库不存在时不要把上一个目录的结果留在表格里。
                clear_hash_rows_async();
                HASH_SELECTED.lock().unwrap().clear();
                HASH_PENDING_WRITE.store(false, Ordering::SeqCst);
                HASH_RESULT_STATE.store(0, Ordering::SeqCst);
                ui.set_hash_rows_writable(false);
                refresh_hash_rows(&ui);
                refresh_hash_info(&ui);
                ui.set_tool_progress(0);
                ui.set_tool_progress_text("0%".into());
                ui.set_hash_scan_summary("当前目录还没有数据库".into());
                ui.set_tool_status("当前目录还没有数据库。".into());
                if announce {
                    post_dialog_labels(
                        DialogKind::Info,
                        "查看数据库",
                        "当前目录还没有数据库，先扫描一次（快速建档即可)再来查看。",
                        false,
                        "确定",
                        "",
                    );
                }
            });
            return;
        }

        let result = hashscan::load_records(&db);
        let _ = slint::invoke_from_event_loop(move || {
            if generation != HASH_VIEW_GEN.load(Ordering::SeqCst) {
                return;
            }
            let Some(ui) = weak.upgrade() else { return; };
            let current_source = raw_path(&ui.get_tool_source().to_string()).unwrap_or_default();
            if hash_path_key(&current_source) != source_key {
                return;
            }
            match result {
                Ok(mut records) => {
                    let count = records.len();
                    hash_sort_rows(&mut records);
                    clear_hash_rows_async();
                    *HASH_ROWS.lock().unwrap() = records;
                    HASH_SELECTED.lock().unwrap().clear();
                    HASH_PENDING_WRITE.store(false, Ordering::SeqCst);
                    HASH_RESULT_STATE.store(0, Ordering::SeqCst);
                    ui.set_hash_rows_writable(false);
                    refresh_hash_rows(&ui);
                    refresh_hash_info(&ui);
                    ui.set_tool_progress(0);
                    ui.set_tool_progress_text("0%".into());
                    ui.set_hash_scan_summary(format!("已从库读取 {count} 条记录").into());
                    ui.set_tool_status(format!("已读取数据库：{}（{count} 条）", db.display()).into());
                    hash_trace(
                        &ui,
                        0,
                        format!(
                            "[结果] 查看目录：成功｜输入={}｜归一化={}｜库={}｜记录={count}",
                            source.display(),
                            plain.display(),
                            db.display()
                        ),
                    );
                }
                Err(error) => {
                    ui.set_tool_status(format!("读取失败：{error}").into());
                    hash_trace(
                        &ui,
                        2,
                        format!("[结果] 查看目录：失败｜库={}｜错误={error}", db.display()),
                    );
                    show_error(&error);
                }
            }
        });
    });
}

/// 对「查看目录」里勾选的记录逐条重算 SHA-256，只把差异留在表里。
/// 差异行会自动勾选，随后可直接沿用现有的「写入数据库」流程。
fn start_hash_check_selected(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_tool_running() {
        hash_trace(&ui, 1, "[结果] 检查选中：跳过（当前有任务运行）");
        return;
    }
    HASH_VIEW_GEN.fetch_add(1, Ordering::SeqCst);
    HASH_SEARCH_GEN.fetch_add(1, Ordering::SeqCst);
    let Some(source) = hash_source_root(&ui) else {
        hash_trace(&ui, 2, "[结果] 检查选中：失败（扫描根目录为空）");
        show_error("请先填写扫描根目录或数据库文件。");
        return;
    };
    let db = hash_db_path(&source);
    if !db.is_file() {
        hash_trace(
            &ui,
            2,
            format!("[结果] 检查选中：失败（数据库不存在）｜库={}", db.display()),
        );
        show_error("当前数据库不存在，请先执行一次扫描。");
        return;
    }
    let root = if source.is_file() {
        source
            .parent()
            .map(Path::to_path_buf)
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(source.clone())
    } else {
        source.clone()
    };
    let selected = HASH_SELECTED.lock().unwrap().clone();
    if selected.is_empty() {
        hash_trace(&ui, 1, "[结果] 检查选中：跳过（未勾选行）");
        show_error("请先勾选要检查的行。");
        return;
    }
    let rels: Vec<String> = HASH_ROWS
        .lock()
        .unwrap()
        .iter()
        .filter(|row| selected.contains(&row.rel_path.to_lowercase()))
        .map(|row| row.rel_path.clone())
        .collect();
    if rels.is_empty() {
        hash_trace(&ui, 1, "[结果] 检查选中：跳过（选中项不在当前结果）");
        show_error("选中的行不在当前结果里，请重新勾选。");
        return;
    }
    let total = rels.len();
    // 查看库后直接检查哈希时还没有扫描会话；补一个，切页后才能恢复这次检查。
    ensure_hash_session(&ui);
    hash_trace(
        &ui,
        0,
        format!(
            "[操作] 检查选中｜目录={}｜库={}｜选中={} 条",
            root.display(),
            db.display(),
            total
        ),
    );
    HASH_SELECTED.lock().unwrap().clear();
    HASH_PENDING_WRITE.store(false, Ordering::SeqCst);
    HASH_RESULT_STATE.store(0, Ordering::SeqCst);
    clear_hash_multi_view();
    clear_hash_rows_async();
    refresh_hash_rows(&ui);
    ui.set_hash_page(1);
    ui.set_tool_running(true);
    ui.set_tool_progress(0);
    ui.set_tool_progress_text(format!("0/{total} 条").into());
    ui.set_hash_scan_summary("".into());
    ui.set_tool_status(format!("正在检查 {total} 条记录的哈希…").into());

    hashscan::clear_cancel();
    let worker = weak.clone();
    std::thread::spawn(move || {
        let mut check_log = ScanLog::new(worker.clone());
        let mut progress = hash_progress_reporter(worker.clone(), "条", None);
        let started = std::time::Instant::now();
        let result = hashscan::check_selected(
            &db,
            &root,
            &rels,
            &mut |message, level| check_log.push(message, level),
            &mut progress,
        );
        match result {
            Ok(outcome) => {
                let checked = outcome.checked;
                let cancelled = outcome.cancelled;
                let mut diff_rows = outcome.rows;
                let diff_count = diff_rows.len();
                let selected_keys: HashSet<String> = diff_rows
                    .iter()
                    .map(|row| row.rel_path.to_lowercase())
                    .collect();
                hash_sort_rows(&mut diff_rows);
                clear_hash_multi_view();
                *HASH_ROWS.lock().unwrap() = diff_rows;
                *HASH_SELECTED.lock().unwrap() = selected_keys;
                HASH_RESULT_STATE.store(1, Ordering::SeqCst);
                HASH_PENDING_WRITE.store(diff_count > 0, Ordering::SeqCst);
                let text = if cancelled {
                    format!("已停止：已检查 {checked}/{total} 条｜发现 {diff_count} 处差异")
                } else {
                    format!(
                        "检查完成：{checked} 条｜发现 {diff_count} 处差异｜耗时 {:.2} 秒",
                        started.elapsed().as_secs_f64()
                    )
                };
                check_log.push(text.clone(), if diff_count > 0 { 1 } else { 0 });
                hash_trace_weak(
                    &worker,
                    0,
                    format!(
                        "[结果] 检查选中：{}｜库={}｜差异={} 条｜耗时 {:.2} 秒",
                        if cancelled { "已停止" } else { "成功" },
                        db.display(),
                        diff_count,
                        started.elapsed().as_secs_f64()
                    ),
                );
                check_log.flush();
                let ui_worker = worker.clone();
                let text_for_ui = text.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_worker.upgrade() {
                        ui.set_hash_page(1);
                        refresh_hash_rows(&ui);
                        refresh_hash_info(&ui);
                        ui.set_hash_scan_summary(text_for_ui.clone().into());
                        ui.set_tool_status(text_for_ui.into());
                        if !cancelled {
                            ui.set_tool_progress(100);
                            ui.set_tool_progress_text(format!("{checked} 条").into());
                        }
                        ui.set_tool_running(false);
                        update_hash_session_from_ui(&ui);
                        if !cancelled && ui.get_hash_done_sound() {
                            play_done_sound();
                        }
                    }
                });
            }
            Err(error) => {
                check_log.push(format!("检查失败：{error}"), 2);
                hash_trace_weak(
                    &worker,
                    2,
                    format!("[结果] 检查选中：失败｜库={}｜错误={error}", db.display()),
                );
                check_log.flush();
                let ui_worker = worker.clone();
                let message = error.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_worker.upgrade() {
                        ui.set_tool_running(false);
                        ui.set_tool_status(format!("检查失败：{message}").into());
                        update_hash_session_from_ui(&ui);
                        show_error(&message);
                    }
                });
            }
        }
    });
}

fn request_hash_fill(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_tool_running() {
        hash_trace(&ui, 1, "[结果] 补全哈希：跳过（当前有任务运行）");
        return;
    }
    let Some(source) = hash_source_root(&ui) else {
        hash_trace(&ui, 2, "[结果] 补全哈希：失败（扫描根目录为空）");
        show_error("请先填写扫描根目录。");
        return;
    };
    ui.set_tool_status("正在统计缺少哈希的记录…".into());
    ui.set_tool_progress_text("正在统计待补哈希…".into());
    let worker = weak.clone();
    // 缺哈希统计是整表聚合；路径解析和 is_file 也一并放后台，网络盘不再卡 UI。
    std::thread::spawn(move || {
        let db = hash_db_path(&source);
        if !db.is_file() {
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = worker.upgrade() else { return; };
                hash_trace(
                    &ui,
                    2,
                    format!("[结果] 补全哈希：失败（数据库不存在）｜库={}", db.display()),
                );
                ui.set_tool_status("补全哈希失败：当前数据库不存在".into());
                show_error("当前数据库不存在，请先执行一次扫描。");
            });
            return;
        }
        let stats = match hashscan::missing_hash_stats(&db) {
            Ok(stats) => stats,
            Err(error) => {
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = worker.upgrade() else { return; };
                    hash_trace(
                        &ui,
                        2,
                        format!("[结果] 补全哈希：失败｜库={}｜错误={error}", db.display()),
                    );
                    ui.set_tool_status(format!("补全哈希失败：{error}").into());
                    show_error(&error);
                });
                return;
            }
        };
        let plain = hash_plain_path(&fs::canonicalize(&source).unwrap_or_else(|_| source.clone()));
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = worker.upgrade() else { return; };
            ui.set_tool_progress_text("0%".into());
            hash_trace(
                &ui,
                0,
                format!(
                    "[操作] 补全哈希｜输入={}｜归一化={}｜库={}｜待补={} 条｜字节={}",
                    source.display(),
                    plain.display(),
                    db.display(),
                    stats.count,
                    stats.bytes
                ),
            );
            if stats.count == 0 {
                hash_trace(&ui, 1, "[结果] 补全哈希：跳过（没有缺少哈希的记录）");
                ui.set_tool_status("补全哈希：所有记录都已有哈希。".into());
                post_dialog_labels(
                    DialogKind::Info,
                    "补全哈希",
                    "这个库里所有有效记录都已经有哈希了。",
                    false,
                    "确定",
                    "",
                );
                return;
            }
            let message = format!(
                "有{} 条记录还没有哈希(合计 {})。\n\n·只写sha256(和校验时间)，大小/修改时间/状态一概不动\n·文件已经不在了的自动跳过，不会误标缺失\n·每算完一条立刻入库，中途停止也不丢\n\n现在开始补算?",
                stats.count,
                hash_size_text_2(stats.bytes)
            );
            *pending_slot().lock().unwrap() = Some(PendingAction::HashFill);
            post_dialog_labels(
                DialogKind::Confirm,
                "补全哈希",
                &message,
                true,
                "是",
                "否",
            );
        });
    });
}

fn export_hash_csv(ui: &AppWindow) {
    let Some(source) = hash_source_root(ui) else {
        hash_trace(ui, 2, "[结果] 导出 CSV：失败（扫描根目录为空）");
        show_error("请先填写扫描根目录。");
        return;
    };
    let default_name = format!(
        "hash_{}.csv",
        chrono::Local::now().format("%Y%m%d_%H%M%S")
    );
    let Some(out) = rfd::FileDialog::new()
        .set_title("导出哈希结果 CSV")
        .set_file_name(default_name)
        .add_filter("CSV", &["csv"])
        .save_file()
    else {
        hash_trace(ui, 1, "[结果] 导出 CSV：取消（未选择输出文件）");
        return;
    };
    ui.set_tool_status("正在导出哈希结果 CSV…".into());
    let weak = ui.as_weak();
    // 导出要整库读取并写文件，百万条库在 UI 线程会直接卡死；路径解析和
    // `is_file` 也一起放后台，避免网络盘上的同步 stat 把窗口拖到「无响应」。
    std::thread::spawn(move || {
        let db = hash_db_path(&source);
        if !db.is_file() {
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return; };
                hash_trace(
                    &ui,
                    2,
                    format!(
                        "[结果] 导出 CSV：失败（数据库不存在）｜目录={}｜库={}",
                        source.display(),
                        db.display()
                    ),
                );
                ui.set_tool_status("导出失败：当前数据库不存在".into());
                show_error("当前数据库不存在，请先扫描或点「查看」。");
            });
            return;
        }
        let result = hashscan::export_csv(&db, Some(&source), &out);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return; };
            match result {
                Ok(count) => {
                    ui.set_tool_status(format!("已导出 {count} 行 → {}", out.display()).into());
                    hash_trace(
                        &ui,
                        0,
                        format!(
                            "[结果] 导出 CSV：成功｜目录={}｜库={}｜输出={}｜行数={count}",
                            source.display(),
                            db.display(),
                            out.display()
                        ),
                    );
                    show_info("导出完成", &format!("已导出 {count} 行到：\n{}", out.display()));
                }
                Err(error) => {
                    ui.set_tool_status(format!("导出失败：{error}").into());
                    hash_trace(
                        &ui,
                        2,
                        format!(
                            "[结果] 导出 CSV：失败｜目录={}｜库={}｜输出={}｜错误={error}",
                            source.display(),
                            db.display(),
                            out.display()
                        ),
                    );
                    show_error(&error);
                }
            }
        });
    });
}

/// Windows `canonicalize` 对 UNC 路径通常返回 `\\?\UNC\server\share\...`。
/// 只去掉 `\\?\` 会得到 `UNC\server\share\...`，这是非法相对路径，后续
/// `is_dir()` 必然失败并误报“目录不存在”。这里统一还原成可用的普通路径：
/// - `\\?\UNC\server\share` → `\\server\share`
/// - `\\?\D:\dir` → `D:\dir`
/// - 卷 GUID 等无法还原的长路径保持原样，避免越改越坏。
fn hash_plain_path(path: &Path) -> PathBuf {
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
        // 盘符路径可以安全去掉前缀；`\\?\Volume{...}` 等保留原样。
        if rest.len() >= 2 && rest.as_bytes()[1] == b':' {
            return PathBuf::from(rest);
        }
    }
    PathBuf::from(text)
}

/// 修复旧版本可能写进管理目录配置的损坏路径，例如 `UNC\server\share\...`。
/// 这类条目如果只在内存里比较，永远匹配不到正常的 `\\server\share\...`。
fn hash_repair_stored_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let text = text.as_ref();
    let lower = text.to_ascii_lowercase();
    if lower.starts_with(r"unc\") {
        return PathBuf::from(format!(r"\\{}", &text[4..]));
    }
    hash_plain_path(path)
}

/// 哈希页操作日志：同时写界面日志面板和 `%APPDATA%\FileToolbox-Rust\hashscan_actions.log`。
/// 界面日志最多 2000 行，且重开程序会清空；文件日志用于事后排查路径、参数和失败原因。
fn append_hash_action_log(message: &str) {
    let path = hash_config_dir().join("hashscan_actions.log");
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(
            file,
            "{} {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            message
        );
    }
}

fn hash_trace_weak(
    weak: &slint::Weak<AppWindow>,
    level: i32,
    message: impl Into<slint::SharedString>,
) {
    let message = message.into();
    append_hash_action_log(message.as_str());
    let time = chrono::Local::now().format("%H:%M:%S").to_string();
    append_hash_session_log(make_log_line(time.into(), message.clone(), level));
    push_tool_log(weak, message, level);
}

fn hash_trace(ui: &AppWindow, level: i32, message: impl Into<slint::SharedString>) {
    hash_trace_weak(&ui.as_weak(), level, message);
}

fn hash_plan_sources_text(plan: &hashscan::MergePlan) -> String {
    if plan.sources.is_empty() {
        return "无".into();
    }
    let total = plan.sources.len();
    let mut text = plan
        .sources
        .iter()
        .take(20)
        .map(|(prefix, db)| {
            if prefix.is_empty() {
                db.display().to_string()
            } else {
                format!("{} => {}", prefix, db.display())
            }
        })
        .collect::<Vec<_>>()
        .join("；");
    if total > 20 {
        text.push_str(&format!("；…（共 {total} 个）"));
    }
    text
}

/// 在资源管理器里选中文件。参数分开传，避免 `/select,"..."` 被错误解析后
/// 打开“文档”或直接调用文件的默认程序。
///
/// 网络盘上的 `canonicalize` / `is_file` 可能卡在 SMB 超时，放到后台线程，
/// 右键菜单点击后界面不会被拖住；错误对话框由 `post_dialog` 负责切回 UI 线程。
fn reveal_path_in_explorer(path: &Path) {
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        let target = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let target = hash_plain_path(&target);
        if !target.is_file() {
            show_info(
                "打开文件所在位置",
                &format!("文件不存在：{}", target.display()),
            );
            return;
        }
        let text = target.to_string_lossy().replace('/', "\\");
        let _ = std::process::Command::new("explorer.exe")
            .arg("/select,")
            .arg(text)
            .spawn();
    });
}

fn hash_relative_display(base: &Path, path: &Path) -> String {
    if let Ok(relative) = path.strip_prefix(base) {
        let text = relative
            .components()
            .filter_map(|part| match part {
                std::path::Component::Normal(value) => Some(value.to_string_lossy().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        return text;
    }
    let base_key = hash_path_key(base);
    let key = hash_path_key(path);
    if key == base_key {
        return String::new();
    }
    key.strip_prefix(&format!("{base_key}\\"))
        .unwrap_or(&key)
        .replace('\\', "/")
        .trim_matches('/')
        .to_string()
}

/// 管理目录里离当前目录最近的、确实包含当前目录记录的上级库。
/// 只在已启用且已登记的目录里找，不遍历文件系统。
fn managed_parent_hash_db(root: &Path) -> Option<(PathBuf, PathBuf)> {
    load_hash_roots();
    let root = hash_plain_path(&fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
    let roots = HASH_ROOTS.lock().unwrap().clone();
    let root_key = hash_path_key(&root);
    let mut candidates: Vec<(usize, PathBuf, PathBuf)> = Vec::new();
    for entry in roots.iter().filter(|entry| entry.enabled && entry.db.is_file()) {
        let parent_root = hash_plain_path(
            &fs::canonicalize(&entry.path).unwrap_or_else(|_| entry.path.clone()),
        );
        let parent_key = hash_path_key(&parent_root);
        if parent_key == root_key || !root_key.starts_with(&format!("{parent_key}\\")) {
            continue;
        }
        candidates.push((
            parent_root.components().count(),
            parent_root,
            hash_plain_path(&entry.db),
        ));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, parent_root, parent_db) in candidates {
        let rel = hash_relative_display(&parent_root, &root);
        if rel.is_empty() {
            continue;
        }
        let prefix = format!("{rel}/");
        if hashscan::db_has_prefix(&parent_db, &prefix).unwrap_or(false) {
            return Some((parent_root, parent_db));
        }
    }
    None
}

/// 文件系统逐级向上找 filehash.db（只查库文件，不扫描普通文件）。
fn filesystem_parent_hash_db(root: &Path) -> Option<(PathBuf, PathBuf)> {
    for parent in root.ancestors().skip(1) {
        let candidate = parent.join("filehash.db");
        if !candidate.is_file() {
            continue;
        }
        let rel = hash_relative_display(parent, root);
        if rel.is_empty() {
            continue;
        }
        let prefix = format!("{rel}/");
        if hashscan::db_has_prefix(&candidate, &prefix).unwrap_or(false) {
            return Some((parent.to_path_buf(), candidate));
        }
    }
    None
}

/// 生成的「用上级库」计划：把上级库中属于目标目录的那一支，映射成目标库的相对路径。
fn parent_merge_plan(
    root: &Path,
    parent_root: &Path,
    parent_db: &Path,
) -> Result<hashscan::MergePlan, String> {
    let root = hash_plain_path(&fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
    let parent_root = hash_plain_path(parent_root);
    let parent_db = hash_plain_path(parent_db);
    let rel = hash_relative_display(&parent_root, &root);
    if rel.is_empty() {
        return Err("上级目录和当前目录相同，不能当作上级库。".into());
    }
    let target_db = hash_plain_path(&hash_db_path(&root));
    if hash_path_key(&target_db) == hash_path_key(&parent_db) {
        return Err("目标库和上级库是同一个文件，无法合并。".into());
    }
    Ok(hashscan::MergePlan {
        target_root: root,
        target_db,
        sources: vec![(String::new(), parent_db)],
        filter_prefix: rel,
        delete_sources: false,
        upward: true,
    })
}

/// 管理目录里的直接下级库（只取最靠上的子库，避免父子库重复合并）。
fn managed_child_sources(root: &Path) -> Vec<(String, PathBuf)> {
    load_hash_roots();
    let root = hash_plain_path(&fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
    let roots = HASH_ROOTS.lock().unwrap().clone();
    let root_key = hash_path_key(&root);
    let target_key = hash_path_key(&hash_db_path(&root));
    let mut candidates: Vec<(usize, PathBuf, PathBuf)> = Vec::new();
    for entry in roots.iter().filter(|entry| entry.enabled && entry.db.is_file()) {
        let child_root = hash_plain_path(
            &fs::canonicalize(&entry.path).unwrap_or_else(|_| entry.path.clone()),
        );
        let child_key = hash_path_key(&child_root);
        if child_key == root_key || !child_key.starts_with(&format!("{root_key}\\")) {
            continue;
        }
        let db = hash_plain_path(&entry.db);
        if hash_path_key(&db) == target_key {
            continue;
        }
        candidates.push((child_root.components().count(), child_root, db));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut chosen: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (_, child_root, db) in candidates {
        let child_key = hash_path_key(&child_root);
        if chosen.iter().any(|(parent, _)| {
            child_key.starts_with(&format!("{}\\", hash_path_key(parent)))
        }) {
            continue;
        }
        if !seen.insert(hash_path_key(&db)) {
            continue;
        }
        chosen.push((child_root, db));
    }
    chosen
        .into_iter()
        .filter_map(|(child_root, db)| {
            let rel = hash_relative_display(&root, &child_root);
            if rel.is_empty() { None } else { Some((rel, db)) }
        })
        .collect()
}

fn hash_child_merge_plan(root: &Path) -> Result<hashscan::MergePlan, String> {
    let raw = root.to_path_buf();
    let root = hash_plain_path(&fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
    if !root.is_dir() {
        return Err(format!(
            "目录不存在：{}（输入：{}）",
            root.display(),
            raw.display()
        ));
    }
    Ok(hashscan::MergePlan {
        target_root: root.clone(),
        target_db: hash_plain_path(&hash_db_path(&root)),
        sources: managed_child_sources(&root),
        filter_prefix: String::new(),
        delete_sources: true,
        upward: false,
    })
}

/// 手动确认后，扫描目标目录里的所有 filehash.db（不合并普通文件）。
fn hash_child_scan_plan(root: &Path) -> Result<hashscan::MergePlan, String> {
    let root = hash_plain_path(&fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
    let own_db = hash_plain_path(&hash_db_path(&root));
    let target_key = hash_path_key(&own_db);
    let mut plan = hashscan::plan_merge(&root, false)?;
    plan.target_root = root;
    plan.target_db = own_db;
    plan.filter_prefix = String::new();
    plan.delete_sources = true;
    plan.upward = false;
    plan.sources.retain(|(_, db)| {
        hash_path_key(db) != target_key && db.is_file()
    });
    Ok(plan)
}

fn remove_managed_hash_dbs(dbs: &[PathBuf]) {
    let keys: HashSet<String> = dbs.iter().map(|db| hash_path_key(db)).collect();
    if keys.is_empty() {
        return;
    }
    let removed = {
        let mut roots = HASH_ROOTS.lock().unwrap();
        let before = roots.len();
        roots.retain(|entry| {
            !keys.contains(&hash_path_key(&entry.db)) || entry.db.is_file()
        });
        before - roots.len()
    };
    if removed > 0 {
        save_hash_roots();
    }
    HASH_ROOT_SELECTION.lock().unwrap().clear();
    HASH_ROOT_ANCHOR.store(-1, Ordering::SeqCst);
}

fn show_merge_confirm(ui: &AppWindow, plan: hashscan::MergePlan) {
    ui.set_tool_progress(0);
    ui.set_tool_progress_text("待确认".into());
    ui.set_tool_status("正在统计待合并的库…".into());
    let weak = ui.as_weak();
    // 每个来源库都要打开库做一次统计；来源多或库在网络盘时，不能放在 UI 线程。
    std::thread::spawn(move || {
        let mut lines = vec![format!(
            "把 {} 个下级库并进本级库：{}",
            plan.sources.len(),
            plan.target_db.display()
        )];
        lines.push("参与合并的库（合并成功后删除数据库文件，并从管理列表移除对应目录）：".into());
        for (prefix, db) in &plan.sources {
            let info = hashscan::db_info(db);
            lines.push(format!(
                "  · {}  {} 条  {}",
                if prefix.is_empty() { "—" } else { prefix },
                info.records,
                db.display()
            ));
        }
        lines.push("· 同一相对路径以较新的记录覆盖较旧记录（上次校验 → 修改时间 → 最后扫描）".into());
        lines.push("· 不删除目标库已有记录；来源库里的「缺失」状态只会覆盖同一条记录".into());
        lines.push("· 哈希值不会被空值覆盖：来源没算哈希时保留目标库已有哈希".into());
        lines.push("· 合并成功后删除来源 filehash.db（连同 -wal / -shm / -journal）".into());
        lines.push("· 只操作数据库，不读取、不修改任何普通文件".into());
        let text = lines.join("\n");
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return; };
            ui.set_tool_progress_text("待确认".into());
            ui.set_tool_status("已找到下级库，确认合并内容后再开始。".into());
            *pending_slot().lock().unwrap() = Some(PendingAction::HashMerge(Box::new(plan)));
            post_dialog_ex(
                DialogKind::Confirm,
                "合并数据库",
                &text,
                true,
                "合并",
                "取消",
                false,
                "",
                42,
            );
        });
    });
}

/// 「合并数据库」：默认只找管理目录里的下级库；没有才询问是否扫描目录。
fn merge_hash_dbs(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_tool_running() {
        hash_trace(&ui, 1, "[结果] 合并数据库：跳过（当前有任务运行）");
        show_info("合并数据库", "当前有任务正在运行，请完成后再操作。");
        return;
    }
    let Some(source) = hash_source_root(&ui) else {
        hash_trace(&ui, 2, "[结果] 合并数据库：失败（扫描根目录为空）");
        show_error("请先填写扫描根目录。");
        return;
    };
    load_hash_roots();
    ui.set_tool_status("正在检查下级库…".into());
    ui.set_tool_progress(0);
    ui.set_tool_progress_text("检查中…".into());
    let worker = weak.clone();
    // canonicalize 和 hash_child_merge_plan 都会访问磁盘（后者还会遍历子目录找库），
    // 网络盘上足以让窗口 5 秒不处理消息；整段预检移到后台。
    std::thread::spawn(move || {
        let normalized = hash_plain_path(&fs::canonicalize(&source).unwrap_or_else(|_| source.clone()));
        let managed_count = HASH_ROOTS.lock().unwrap().len();
        let plan = hash_child_merge_plan(&source);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = worker.upgrade() else { return; };
            hash_trace(
                &ui,
                0,
                format!(
                    "[操作] 合并数据库｜输入={}｜归一化={}｜目标库={}｜管理目录={} 条",
                    source.display(),
                    normalized.display(),
                    hash_db_path(&normalized).display(),
                    managed_count
                ),
            );
            match plan {
                Ok(plan) => {
                    hash_trace(
                        &ui,
                        0,
                        format!(
                            "[结果] 合并数据库：计划｜目标目录={}｜目标库={}｜来源库 {} 个={}",
                            plan.target_root.display(),
                            plan.target_db.display(),
                            plan.sources.len(),
                            hash_plan_sources_text(&plan)
                        ),
                    );
                    if plan.sources.is_empty() {
                        ui.set_tool_progress_text("待确认".into());
                        ui.set_tool_status("没有登记下级库，可继续扫描目录查找。".into());
                        hash_trace(&ui, 0, "[结果] 合并数据库：管理目录未找到下级库，等待确认扫描目录");
                        *pending_slot().lock().unwrap() =
                            Some(PendingAction::HashMergeScan(source.clone()));
                        post_dialog_labels(
                            DialogKind::Confirm,
                            "合并数据库",
                            "管理扫描目录里没有找到当前目录的下级库。\n\n是否扫描目标目录，查找未登记的 filehash.db？\n只查找库文件，不扫描普通文件。",
                            true,
                            "扫描查找",
                            "取消",
                        );
                        return;
                    }
                    show_merge_confirm(&ui, plan);
                }
                Err(error) => {
                    hash_trace(
                        &ui,
                        2,
                        format!(
                            "[结果] 合并数据库：失败｜输入={}｜归一化={}｜错误={}",
                            source.display(),
                            normalized.display(),
                            error
                        ),
                    );
                    ui.set_tool_progress_text("0%".into());
                    ui.set_tool_status(format!("合并数据库失败：{error}").into());
                    show_error(&error);
                }
            }
        });
    });
}

fn merge_hash_dbs_scan(weak: &slint::Weak<AppWindow>, source: PathBuf) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_tool_running() {
        hash_trace(&ui, 1, "[结果] 合并数据库·扫描查找：跳过（当前有任务运行）");
        show_info("合并数据库", "当前有任务正在运行，请完成后再操作。");
        return;
    }
    hash_trace(
        &ui,
        0,
        format!("[操作] 合并数据库·扫描查找｜目录={}", source.display()),
    );
    ui.set_tool_running(true);
    ui.set_tool_status("正在扫描下级库…".into());
    ui.set_tool_progress(0);
    ui.set_tool_progress_text("扫描中…".into());
    let worker = weak.clone();
    std::thread::spawn(move || {
        let result = hash_child_scan_plan(&source);
        let worker2 = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker2.upgrade() {
                ui.set_tool_running(false);
                ui.set_tool_progress(100);
                ui.set_tool_progress_text("查找完成".into());
                match result {
                    Ok(plan) if plan.sources.is_empty() => {
                        hash_trace(
                            &ui,
                            1,
                            format!(
                                "[结果] 合并数据库·扫描查找：未找到下级库｜目录={}",
                                plan.target_root.display()
                            ),
                        );
                        post_dialog_labels(
                            DialogKind::Info,
                            "合并数据库",
                            "扫描目标目录后也没有找到下级 filehash.db。",
                            false,
                            "确定",
                            "",
                        );
                    }
                    Ok(plan) => {
                        hash_trace(
                            &ui,
                            0,
                            format!(
                                "[结果] 合并数据库·扫描查找：找到 {} 个下级库｜目标目录={}｜目标库={}｜来源={}",
                                plan.sources.len(),
                                plan.target_root.display(),
                                plan.target_db.display(),
                                hash_plan_sources_text(&plan)
                            ),
                        );
                        show_merge_confirm(&ui, plan);
                    }
                    Err(error) => {
                        hash_trace(
                            &ui,
                            2,
                            format!(
                                "[结果] 合并数据库·扫描查找：失败｜目录={}｜错误={}",
                                source.display(),
                                error
                            ),
                        );
                        show_error(&error);
                    }
                }
            }
        });
    });
}

fn execute_hash_merge(weak: &slint::Weak<AppWindow>, plan: hashscan::MergePlan) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_tool_running() {
        hash_trace(&ui, 1, "[结果] 合并数据库·执行：跳过（当前有任务运行）");
        return;
    }
    hash_trace(
        &ui,
        0,
        format!(
            "[操作] 合并数据库·执行｜目标目录={}｜目标库={}｜来源库 {} 个={}｜过滤前缀={}｜删除来源={}｜上级模式={}",
            plan.target_root.display(),
            plan.target_db.display(),
            plan.sources.len(),
            hash_plan_sources_text(&plan),
            if plan.filter_prefix.is_empty() { "无" } else { &plan.filter_prefix },
            plan.delete_sources,
            plan.upward
        ),
    );
    ui.set_tool_running(true);
    ui.set_tool_status("正在合并数据库…".into());
    ui.set_tool_progress(0);
    ui.set_tool_progress_text("0%".into());
    let target_root = plan.target_root.clone();
    let target_db = plan.target_db.clone();
    let upward = plan.upward;
    let delete_sources = plan.delete_sources;
    let source_dbs: Vec<PathBuf> = plan.sources.iter().map(|(_, db)| db.clone()).collect();
    let worker = weak.clone();
    std::thread::spawn(move || {
        let logger = worker.clone();
        let mut log = move |message: String, level: u8| {
            push_tool_log(&logger, message, i32::from(level));
        };
        let mut progress = hash_progress_reporter(worker.clone(), "条", None);
        let result = hashscan::merge_dbs_with_progress(&plan, &mut log, &mut progress);
        let ui_worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_worker.upgrade() {
                ui.set_tool_running(false);
                match result {
                    Ok(summary) => {
                        if delete_sources {
                            remove_managed_hash_dbs(&source_dbs);
                        }
                        let text = if upward {
                            format!(
                                "用上级库完成：新增 {}｜更新 {}｜跳过 {}",
                                summary.inserted, summary.updated, summary.skipped
                            )
                        } else {
                            format!(
                                "合并完成：新增 {}｜更新 {}｜跳过 {}｜删除来源库 {} 个",
                                summary.inserted, summary.updated, summary.skipped, summary.removed
                            )
                        };
                        hash_trace(
                            &ui,
                            0,
                            format!(
                                "[结果] 合并数据库·执行：成功｜{}｜目标库={}",
                                text,
                                target_db.display()
                            ),
                        );
                        upsert_hash_root(
                            &target_root,
                            &target_db,
                            Some(if upward { "用上级库" } else { "合并数据库" }),
                            true,
                        );
                        ui.set_tool_source(target_root.to_string_lossy().to_string().into());
                        hash_source_changed(&ui);
                        load_hash_view(&ui);
                        refresh_hash_roots(&ui);
                        ui.set_tool_progress(100);
                        ui.set_tool_progress_text("100%".into());
                        ui.set_tool_status(text.clone().into());
                        ui.set_hash_scan_summary(text.into());
                        refresh_hash_info(&ui);
                    }
                    Err(error) => {
                        hash_trace(
                            &ui,
                            2,
                            format!(
                                "[结果] 合并数据库·执行：失败｜目标库={}｜错误={}",
                                target_db.display(),
                                error
                            ),
                        );
                        ui.set_tool_status(format!("合并失败：{error}").into());
                        show_error(&error);
                    }
                }
            }
        });
    });
}

fn apply_parent_hash_db(
    weak: &slint::Weak<AppWindow>,
    source: &Path,
    parent_root: &Path,
    parent_db: &Path,
) {
    let Some(ui) = weak.upgrade() else { return; };
    ui.set_tool_status("正在生成上级库合并计划…".into());
    let worker = weak.clone();
    let source = source.to_path_buf();
    let parent_root = parent_root.to_path_buf();
    let parent_db = parent_db.to_path_buf();
    // parent_merge_plan 要读库确认前缀、目标库是否存在；网络盘上不能在 UI 线程做。
    std::thread::spawn(move || {
        let result = parent_merge_plan(&source, &parent_root, &parent_db);
        let target_exists = result
            .as_ref()
            .map(|plan| plan.target_db.is_file())
            .unwrap_or(false);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = worker.upgrade() else { return; };
            let plan = match result {
                Ok(plan) => plan,
                Err(error) => {
                    hash_trace(
                        &ui,
                        2,
                        format!(
                            "[结果] 用上级库：计划失败｜当前目录={}｜上级目录={}｜上级库={}｜错误={}",
                            source.display(),
                            parent_root.display(),
                            parent_db.display(),
                            error
                        ),
                    );
                    ui.set_tool_status(format!("用上级库失败：{error}").into());
                    show_info("用上级库", &error);
                    return;
                }
            };
            hash_trace(
                &ui,
                0,
                format!(
                    "[操作] 用上级库·计划｜当前目录={}｜上级目录={}｜上级库={}｜目标库={}｜过滤前缀={}",
                    source.display(),
                    parent_root.display(),
                    parent_db.display(),
                    plan.target_db.display(),
                    if plan.filter_prefix.is_empty() { "无" } else { &plan.filter_prefix }
                ),
            );
            let lines = vec![
                format!("找到上级库：{}", parent_db.display()),
                format!("当前扫描目录：{}", source.display()),
                format!(
                    "目标库：{}（{}）",
                    plan.target_db.display(),
                    if target_exists { "已存在，按较新记录合并" } else { "不存在，将直接生成" }
                ),
                "只取上级库中属于当前扫描目录的记录；不读取、不修改普通文件。".into(),
                "同一路径新记录覆盖旧记录，空哈希不覆盖已有哈希；不删除上级库。".into(),
                String::new(),
                "是否继续？".into(),
            ];
            *pending_slot().lock().unwrap() = Some(PendingAction::HashMerge(Box::new(plan)));
            post_dialog_ex(
                DialogKind::Confirm,
                "用上级库",
                &lines.join("\n"),
                true,
                "开始",
                "取消",
                false,
                "",
                48,
            );
        });
    });
}

/// 「用上级库」：先在管理目录里找上级库（不遍历文件系统），找不到再询问是否逐级查找。
fn use_parent_hash_db(ui: &AppWindow, _allow_filesystem: bool) {
    let Some(source) = hash_source_root(ui) else {
        hash_trace(ui, 2, "[结果] 用上级库：失败（扫描根目录为空）");
        show_error("请先填写扫描根目录。");
        return;
    };
    if ui.get_tool_running() {
        hash_trace(ui, 1, "[结果] 用上级库：跳过（当前有任务运行）");
        show_info("用上级库", "当前有任务正在运行，请完成后再操作。");
        return;
    }
    let root = source.clone();
    hash_trace(
        ui,
        0,
        format!("[操作] 用上级库·查找｜输入={}", source.display()),
    );
    ui.set_tool_running(true);
    ui.set_tool_status("正在查找上级库…".into());
    ui.set_tool_progress(0);
    ui.set_tool_progress_text("查找中…".into());
    let worker = ui.as_weak();
    std::thread::spawn(move || {
        let found = managed_parent_hash_db(&root);
        let worker2 = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker2.upgrade() {
                ui.set_tool_running(false);
                ui.set_tool_progress(100);
                ui.set_tool_progress_text("查找完成".into());
                if let Some((parent_root, parent_db)) = found {
                    hash_trace(
                        &ui,
                        0,
                        format!(
                            "[结果] 用上级库·查找：找到｜当前目录={}｜上级目录={}｜上级库={}",
                            root.display(),
                            parent_root.display(),
                            parent_db.display()
                        ),
                    );
                    apply_parent_hash_db(&ui.as_weak(), &root, &parent_root, &parent_db);
                } else {
                    hash_trace(
                        &ui,
                        1,
                        format!(
                            "[结果] 用上级库·查找：管理目录未找到上级库｜当前目录={}",
                            root.display()
                        ),
                    );
                    *pending_slot().lock().unwrap() =
                        Some(PendingAction::HashParentScan(root.clone()));
                    post_dialog_labels(
                        DialogKind::Confirm,
                        "用上级库",
                        "管理扫描目录里没有找到当前目录的上级库。\n\n是否逐级向上查找 filehash.db，直到该盘符的根目录？\n只检查各级目录下有没有库文件，不扫描普通文件。",
                        true,
                        "逐级查找",
                        "取消",
                    );
                }
            }
        });
    });
}

fn start_parent_hash_search(weak: &slint::Weak<AppWindow>, source: PathBuf) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_tool_running() {
        hash_trace(&ui, 1, "[结果] 逐级查找上级库：跳过（当前有任务运行）");
        show_info("用上级库", "当前有任务正在运行，请完成后再操作。");
        return;
    }
    hash_trace(
        &ui,
        0,
        format!("[操作] 逐级查找上级库｜起点={}", source.display()),
    );
    ui.set_tool_running(true);
    ui.set_tool_status("正在逐级查找上级库…".into());
    ui.set_tool_progress(0);
    ui.set_tool_progress_text("查找中…".into());
    let worker = weak.clone();
    std::thread::spawn(move || {
        let found = filesystem_parent_hash_db(&source);
        let worker2 = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker2.upgrade() {
                ui.set_tool_running(false);
                ui.set_tool_progress(100);
                ui.set_tool_progress_text("查找完成".into());
                if let Some((parent_root, parent_db)) = found {
                    hash_trace(
                        &ui,
                        0,
                        format!(
                            "[结果] 逐级查找上级库：找到｜起点={}｜上级目录={}｜上级库={}",
                            source.display(),
                            parent_root.display(),
                            parent_db.display()
                        ),
                    );
                    apply_parent_hash_db(&ui.as_weak(), &source, &parent_root, &parent_db);
                } else {
                    hash_trace(
                        &ui,
                        1,
                        format!(
                            "[结果] 逐级查找上级库：未找到｜起点={}",
                            source.display()
                        ),
                    );
                    post_dialog_labels(
                        DialogKind::Info,
                        "没有上级库",
                        "逐级向上直到盘符根目录都没有找到当前目录可用的 filehash.db。\n\n只能通过扫描模式新建数据库：先用「快速建档」或「完整建档」。",
                        false,
                        "确定",
                        "",
                    );
                }
            }
        });
    });
}

fn find_parent_hash_db(ui: &AppWindow) {
    use_parent_hash_db(ui, false);
}

fn apply_tool_defaults(ui: &AppWindow, page: i32) {
    let previous = LAST_TOOL_PAGE.swap(page, Ordering::SeqCst);
    // 离开哈希页时先留一份会话快照，再让下面的通用默认值清空 tool_*。
    // 必须在重置之前保存，否则模式、抽样比例、提示音、日志都已经丢了。
    if previous == 20 && previous != page {
        save_hash_page_state(ui);
    }
    // 切页后，上一页可能还在后台读库 / 跨库搜索；先抬代际号，旧结果回来时直接丢弃。
    HASH_VIEW_GEN.fetch_add(1, Ordering::SeqCst);
    HASH_SEARCH_GEN.fetch_add(1, Ordering::SeqCst);
    if previous >= 0 && previous != page {
        save_current_tool_dirs(ui, previous);
    }
    // 回到哈希页且本次进程里还有扫描会话：恢复原会话，不走“新页面默认值”。
    // 结果行复用 HASH_ROWS，不在这里读库，也不调用 clear_hash_rows_async。
    if page == 20 {
        let saved = HASH_PAGE_STATE.lock().unwrap().clone();
        if let Some(state) = saved {
            load_tool_dirs(ui, page);
            restore_hash_page_state(ui, &state);
            refresh_hash_info(ui);
            refresh_hash_roots(ui);
            refresh_hash_rows(ui);
            return;
        }
    }
    ui.set_tool_text("".into());
    ui.set_tool_text2("".into());
    ui.set_tool_number(0);
    ui.set_tool_number2(50);
    if page == 20 {
        ui.set_tool_number(20);
        ui.set_hash_done_sound(false);
        // 低速扫描是本次进程内的用户选择：页面重建/切换回来时恢复，
        // 不因页面默认值重新勾上；软件关闭后 static 回到 true。
        ui.set_hash_slow_scan(HASH_SLOW_SCAN.load(Ordering::SeqCst));
    }
    ui.set_tool_text2_follow(false);
    // 哈希页默认快速预检，避免误改库。
    ui.set_tool_select(if page == 20 { 1 } else { 0 });
    ui.set_tool_check1(false);
    ui.set_tool_check2(false);
    ui.set_tool_check3(false);
    ui.set_tool_check4(false);
    ui.set_tool_check5(false);
    ui.set_tool_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    ui.set_tool_status("设置路径与参数后点击开始。".into());
    // 所有页面日志默认折叠；下面按用户清单把指定页默认展开。
    ui.set_tool_log_expanded(false);
    ui.set_rename_log_expanded(false);
    ui.set_group_log_expanded(false);
    ui.set_flatten_log_expanded(false);
    ui.set_empty_log_expanded(false);
    match page {
        0 => ui.set_group_log_expanded(true),
        2 => ui.set_flatten_log_expanded(true),
        3 => ui.set_empty_log_expanded(true),
        4 => {
            ui.set_tool_check1(true);
            ui.set_tool_check2(true);
            ui.set_tool_check3(true);
            ui.set_tool_log_expanded(true);
        }
        5 => {
            ui.set_tool_number(3);
            ui.set_tool_text("1".into());
        }
        6 => {
            ui.set_tool_number(1);
            ui.set_tool_text("1".into());
        }
        7 => {
            // 常用压制默认：高清 + H.265，质量 18；preset 随编码器刷新（NVENC HEVC → p4）。
            ui.set_vc_mode(1);
            ui.set_vc_codec(0);
            ui.set_vc_quality(18);
            VC_CONCURRENCY_TOUCHED.store(false, Ordering::SeqCst);
            ui.set_vc_concurrency(1);
            ui.set_vc_burn(true);
            ui.set_vc_keep_dv(false);
            ui.set_vc_move_success(true);
            ui.set_vc_move_fail(true);
            ui.set_vc_move_grow(true);
            ui.set_vc_show_console(false);
            ui.set_vc_done_sound(false);
            ui.set_vc_overall_progress(0);
            ui.set_vc_overall_text("0%（0/0）".into());
            ui.set_vc_selected_count(0);
            ui.set_vc_all_selected(false);
            refresh_video_preset_list(ui);
            refresh_video_list(ui);
            refresh_video_param_ui(ui);
        }
        8 => {
            ui.set_tool_check1(true);
            // v2.12：默认跳过 5 分钟以上的片段
            ui.set_tool_check4(true);
        }
        9 => {
            ui.set_tool_text("mp4 mkv mov avi ts flv wmv webm m4v".into());
            ui.set_tool_log_expanded(true);
        }
        10 => {
            ui.set_tool_text(
                "ts flv mp4 mkv mov m4v avi wmv webm mpg mpeg m2ts mts f4v 3gp rmvb rm asf vob"
                    .into(),
            );
            ui.set_tool_number(1);
            ui.set_tool_check1(true);
            ui.set_tool_check2(true);
            ui.set_tool_check3(true);
            ui.set_tool_check4(false);
            ui.set_tool_log_expanded(true);
        }
        11 => {
            ui.set_tool_text("mp4 mkv mov avi ts flv wmv webm m4v".into());
            ui.set_tool_text2("srt ass ssa sub".into());
            ui.set_tool_check4(true);
            ui.set_tool_log_expanded(true);
        }
        12 => {
            ui.set_tool_number(100);
            ui.set_tool_check1(true);
            ui.set_tool_log_expanded(true);
        }
        13 => {
            ui.set_tool_number(100);
            ui.set_tool_check1(true);
            ui.set_tool_check2(true);
            // 进入页面时就先提醒，避免列表里堆了几十张图、点开始后才发现
            // 走的是很慢的内置 JPEG 编码器。
            if previous != 13
                && image_options().lock().unwrap().encoder == 0
                && !image_compress::mozjpeg_available()
            {
                show_warning(
                    "未找到 bin\\mozjpeg（cjpeg/jpegtran）。\n\
                     本次图片压缩会回退到内置 JPEG 编码器，24MP/高质量图片可能非常慢。\n\
                     请把 bin\\mozjpeg 放到 exe 同级目录。",
                );
            }
        }
        14 => {
            ui.set_tool_text("记录".into());
            // 默认按文件夹分组输出 md 小标题；原图名称仍由用户按需开启。
            ui.set_tool_check1(false);
            ui.set_tool_check2(true);
            ui.set_tool_check3(false);
        }
        15 => {
            ui.set_tool_text("C:/Windows/Fonts/simhei.ttf".into());
            ui.set_tool_text2("50".into());
            ui.set_tool_number2(50);
            ui.set_tool_number(16);
        }
        16 => {
            ui.set_tool_text(".txt".into());
            ui.set_tool_text2(".txt".into());
            ui.set_tool_text2_follow(true);
            ui.set_tool_log_expanded(true);
        }
        18 => {
            ui.set_tool_text("加密".into());
            ui.set_tool_text2("zip rar 7z".into());
            ui.set_tool_log_expanded(true);
        }
        19 => {
            ui.set_tool_number(8);
            ui.set_tool_text("5".into());
            ui.set_rs_mode(0);
            ui.set_rs_backup_source("".into());
            ui.set_rs_backup_output("".into());
            ui.set_rs_restore_source("".into());
            ui.set_rs_restore_output("".into());
            ui.set_rs_shares(8);
            ui.set_rs_threshold(5);
            ui.set_rs_password("".into());
            ui.set_rs_restore_password("".into());
            ui.set_rs_encrypt(false);
            ui.set_rs_encrypt_filename(false);
            ui.set_tool_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
            ui.set_tool_status("设置备份/恢复参数后点击对应按钮。".into());
            ui.set_tool_log_expanded(true);
            refresh_resobackup_info(ui);
        }
        20 => {
            ui.set_tool_select(1);
            ui.set_tool_number(20);
            clear_hash_rows_async();
            HASH_SELECTED.lock().unwrap().clear();
            HASH_PENDING_WRITE.store(false, Ordering::SeqCst);
            ui.set_tool_status("选择扫描目录和模式后点击开始。".into());
        }
        21 => {
            ui.set_tool_number(16);
            ui.set_tool_check1(true);
            ui.set_tool_log_expanded(true);
        }
        _ => {}
    }
    load_tool_dirs(ui, page);
    if page == 20 {
        refresh_hash_info(ui);
        refresh_hash_roots(ui);
        // 进入哈希页时预热当前库，但绝不在这里同步读整库：百万条库在 UI 线程
        // 要 4 秒左右，网络盘更久，足以让 Windows 直接把窗口标成「未响应」。
        if hash_source_root(ui).is_some() {
            load_hash_view_ex(ui, false);
        } else {
            refresh_hash_rows(ui);
        }
    }
}

fn is_migrated(page: usize) -> bool {
    matches!(page, 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15 | 16 | 17 | 18 | 19 | 20 | 21)
}

fn log_chars(time: &str, message: &str) -> i32 {
    (time.chars().count() + message.chars().count() + 2).min(i32::MAX as usize) as i32
}

fn make_log_line(
    time: slint::SharedString,
    message: slint::SharedString,
    level: i32,
) -> LogLine {
    let chars = log_chars(time.as_str(), message.as_str());
    LogLine {
        time,
        message,
        level,
        chars,
    }
}

fn start_tool(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    if ui.get_tool_running() {
        return;
    }
    let page = ui.get_current_page() as usize;
    if !is_migrated(page) {
        show_info(
            "尚未迁移",
            "该页面仍在迁移中，Rust 版暂不执行。\n请使用 Python 版完成这项操作。",
        );
        return;
    }
    let raw = ui.get_tool_source().to_string();
    let source_opt = raw_path(&raw);
    // ⑧/⑬：待处理列表里有文件时不再要求源目录。
    let explicit_files = if page == 7 {
        video_items_snapshot()
    } else if page == 13 {
        image_items_snapshot()
    } else {
        Vec::new()
    };
    let source = if matches!(page, 7 | 13) && !explicit_files.is_empty() {
        source_opt
            .filter(|path| path.exists())
            .unwrap_or_else(|| explicit_files[0].clone())
    } else {
        let Some(source) = source_opt else {
            show_error(if page == 7 {
                "请把视频拖入待处理列表，或填写有效的视频文件 / 目录！"
            } else if page == 13 {
                "请把图片拖入待处理列表，或填写有效的图片目录！"
            } else {
                "请填写有效的源目录！"
            });
            return;
        };
        // ⑳ 备份/恢复、⑧ 视频压制的输入可以是文件；其余页面要求目录。
        if page == 19 {
            if !source.is_file() {
                show_error("请填写要备份 / 恢复的文件路径（.rsmeta 或 .rs.NNN）。");
                return;
            }
        } else if page == 7 {
            if !source.is_file() && !source.is_dir() {
                show_error("请填写有效的视频文件或目录！");
                return;
            }
        } else if page == 13 {
            if !source.is_file() && !source.is_dir() {
                show_error("请填写有效的图片文件或目录！");
                return;
            }
        } else if !source.is_dir() {
            show_error("请填写有效的源目录！");
            return;
        }
        source
    };

    if page == 5 || page == 6 {
        start_rename_plan(weak, page, source);
        return;
    }

    let output = raw_path(&ui.get_tool_output().to_string());
    if page == 21 && output.is_none() {
        show_error("请填写目标目录！");
        return;
    }

    let request = ToolRequest {
        page,
        source,
        output,
        text: ui.get_tool_text().to_string(),
        number: i64::from(ui.get_tool_number()),
        check1: ui.get_tool_check1(),
        check2: ui.get_tool_check2(),
        check3: ui.get_tool_check3(),
        check4: ui.get_tool_check4(),
        check5: ui.get_tool_check5(),
        select: ui.get_tool_select(),
        text2: if page == 15 {
            ui.get_tool_number2().to_string()
        } else {
            ui.get_tool_text2().to_string()
        },
        files: explicit_files,
    };

    if page == 21 {
        let non_empty = request
            .output
            .as_ref()
            .map(|dst| {
                std::fs::read_dir(dst)
                    .map(|mut entries| entries.next().is_some())
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if non_empty {
            request_confirm(
                "目标文件夹非空：Robocopy 不会删除多余文件，但同名文件会以源为准覆盖。\n确认继续？",
                PendingAction::Tool(request),
            );
            return;
        }
    }

    if page == 7 && request.check2 {
        request_confirm(
            "压制完成后会把源文件移到 success/（失败移到 error/，成品比源大则两者进 oversize/）。\n确认继续？",
            PendingAction::Tool(request),
        );
        return;
    }
    if page == 19 {
        let action = if request.select == 1 { "恢复 backup" } else { "分片备份" };
        request_confirm(
            &format!(
                "将对【{}】执行：{action}。\n该操作会写入目标目录，确认继续？",
                request.source.display()
            ),
            PendingAction::Tool(request),
        );
        return;
    }
    if page == 20 && matches!(request.select, 0 | 2) {
        request_confirm(
            "该模式会写入 / 删除 filehash.db 里的记录（只动库，不碰硬盘文件）。\n确认继续？",
            PendingAction::Tool(request),
        );
        return;
    }

    if matches!(page, 4 | 17) {
        let action = if page == 4 {
            "移动/提取实况图"
        } else {
            "按 TXT 首行重命名文件"
        };
        request_confirm(
            &format!(
                "将对【{}】执行：{action}。\n该操作会修改原文件，建议先备份。确认继续？",
                request.source.display()
            ),
            PendingAction::Tool(request),
        );
        return;
    }

    begin_tool(weak, request);
}

/// ⑥⑦：先在后台生成改名计划，再用确认框列出预览；确认后才两阶段执行。
fn start_rename_plan(weak: &slint::Weak<AppWindow>, page: usize, source: PathBuf) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    ui.set_tool_source(source.to_string_lossy().to_string().into());
    ui.set_tool_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    ui.set_tool_running(true);
    ui.set_tool_status("正在生成改名预览，请稍候…".into());

    // ⑥：check2=仅处理文件夹，check3=递归子目录；⑦：check3=仅处理文件夹。
    let folders_only = if page == 5 {
        ui.get_tool_check2()
    } else {
        ui.get_tool_check3()
    };
    let recursive = page == 5 && ui.get_tool_check3();
    let seq_mode = if ui.get_tool_check1() {
        SeqMode::Prefix
    } else {
        SeqMode::All
    };
    let width = ui.get_tool_number().max(0) as usize;
    let start = ui.get_tool_text().trim().parse::<i64>().unwrap_or(1);
    let trim_mode = match ui.get_tool_select() {
        1 => TrimMode::Add,
        2 => TrimMode::Replace,
        _ => TrimMode::Delete,
    };
    let options = TrimOptions {
        start,
        count: ui.get_tool_number().max(0) as usize,
        from_end: ui.get_tool_check1(),
        include_ext: ui.get_tool_check2(),
        add_at_end: ui.get_tool_check1(),
        text: ui.get_tool_text().to_string(),
        replacement: ui.get_tool_text2().to_string(),
    };

    let worker = weak.clone();
    std::thread::spawn(move || {
        let result = if page == 5 {
            rename_tools::plan_seq(&source, recursive, folders_only, seq_mode, width, start)
        } else {
            rename_tools::plan_trim(&source, false, folders_only, trim_mode, &options)
        };
        let worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = worker.upgrade() else {
                return;
            };
            ui.set_tool_running(false);
            match result {
                Ok(plan) => {
                    if plan.changes.is_empty() {
                        ui.set_tool_status("没有需要处理的项。".into());
                        let mut message = String::from("没有需要改名的项。");
                        if !plan.skipped.is_empty() {
                            message.push_str(&format!(
                                "\n跳过 {} 个（名称为空或与原名相同）。",
                                plan.skipped.len()
                            ));
                        }
                        show_info("预览结果", &message);
                        return;
                    }
                    let preview = rename_tools::preview_text(&plan, 12);
                    let count = plan.changes.len();
                    let skipped = plan.skipped.len();
                    ui.set_tool_status(
                        format!("预览完成：待改名 {count} 个，跳过 {skipped} 个；确认后执行。").into(),
                    );
                    let message = format!(
                        "待改名 {count} 个，跳过 {skipped} 个。\n\n{preview}\n\n操作不可自动恢复，建议先备份。"
                    );
                    *pending_slot().lock().unwrap() = Some(PendingAction::RenameTool(plan));
                    post_dialog(DialogKind::Confirm, "确认执行重命名", &message, true, "确认执行");
                }
                Err(message) => {
                    ui.set_tool_status(format!("预览失败：{message}").into());
                    show_error(&message);
                }
            }
        });
    });
}

fn execute_tool_plan(weak: &slint::Weak<AppWindow>, plan: rename_tools::Plan) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    if ui.get_tool_running() {
        return;
    }
    ui.set_tool_running(true);
    ui.set_tool_status("正在执行重命名，请稍候…".into());
    let worker = weak.clone();
    std::thread::spawn(move || {
        let logger = worker.clone();
        let mut log = move |message: String| push_tool_log(&logger, message, 0);
        let result = fsops::apply_two_phase(&plan.changes, &mut log);
        let status = format!(
            "完成：成功 {} 个，失败 {} 个，跳过 {} 个",
            result.success, result.failed, result.skipped
        );
        let worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker.upgrade() {
                ui.set_tool_running(false);
                ui.set_tool_status(status.clone().into());
                show_info("执行完成", &status);
            }
        });
    });
}

// ===== ⑦ 文件名处理（序号命名 + 删除 / 添加 / 替换）：文件列表模式 =====

static EDIT_ITEMS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
/// 原始拖入/选择的路径（文件夹不展开）。切换「遍历子文件夹 / 仅处理文件夹」时据此重新展开。
static EDIT_SOURCE: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
static EDIT_PLAN: OnceLock<Mutex<Option<rename_tools::Plan>>> = OnceLock::new();
/// 资源管理器多选拖入时 winit 会逐个文件触发事件，这里先攒 200ms 再一次性添加。
static EDIT_DROP_PENDING: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
static EDIT_DROP_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 读取过程中又拖入的项目，等上一轮扫描结束后自动接着添加。
static EDIT_DEFERRED_ADD: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
/// 每种扫描模式最近一次展开结果缓存：key = (仅处理文件夹, 生效的递归开关)。
/// 只在源路径集合不变时有效；新增源路径后由调用方维护（当前模式增量合并、其余模式失效）。
static EDIT_SCAN_CACHE: OnceLock<Mutex<HashMap<(bool, bool), Vec<PathBuf>>>> = OnceLock::new();

fn edit_scan_cache() -> &'static Mutex<HashMap<(bool, bool), Vec<PathBuf>>> {
    EDIT_SCAN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 仅文件夹模式下递归开关不生效，归一化缓存 key。
fn edit_scan_key(dirs_only: bool, recursive: bool) -> (bool, bool) {
    (dirs_only, !dirs_only && recursive)
}

fn edit_deferred_add() -> &'static Mutex<Vec<PathBuf>> {
    EDIT_DEFERRED_ADD.get_or_init(|| Mutex::new(Vec::new()))
}

fn edit_drop_pending() -> &'static Mutex<Vec<PathBuf>> {
    EDIT_DROP_PENDING.get_or_init(|| Mutex::new(Vec::new()))
}

fn edit_items() -> &'static Mutex<Vec<PathBuf>> {
    EDIT_ITEMS.get_or_init(|| Mutex::new(Vec::new()))
}

fn edit_source() -> &'static Mutex<Vec<PathBuf>> {
    EDIT_SOURCE.get_or_init(|| Mutex::new(Vec::new()))
}

/// ⑧ 待处理视频列表（只存视频文件）。
static VIDEO_ITEMS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
/// ⑧ 列表里每行的媒体信息 / 状态 / 进度。
static VIDEO_STATE: OnceLock<Mutex<HashMap<PathBuf, VideoRowState>>> = OnceLock::new();
/// ⑧ 勾选的待处理文件。
static VIDEO_SELECTED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
/// ⑧ Shift 连选 / 框选的锚点（当前列表行号）。
static VIDEO_SELECT_ANCHOR: AtomicI32 = AtomicI32::new(-1);
/// 资源管理器多选拖入时逐文件事件先攒批。
static VIDEO_DROP_PENDING: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
static VIDEO_DROP_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// ⑬ 图片压缩：待处理图片（拖入列表）。
static TOOL_IMAGES: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
/// ⑬ 图片压缩：每个文件的处理状态。
static IMAGE_STATE: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();

#[derive(Clone)]
struct ImageOptionsState {
    save_mode: i32,
    output_dir: String,
    enable_compress: bool,
    keep_exif: bool,
    encoder: i32,
    collect_failed: bool,
    fail_dir: String,
    out_format: i32,
    quality: i32,
    multithread: bool,
    remember: bool,
    force: bool,
    enable_log: bool,
}

impl Default for ImageOptionsState {
    fn default() -> Self {
        Self {
            save_mode: 0,
            output_dir: String::new(),
            enable_compress: true,
            keep_exif: true,
            encoder: 0,
            collect_failed: false,
            fail_dir: "dist".into(),
            out_format: 1,
            quality: 100,
            multithread: true,
            remember: true,
            force: false,
            enable_log: true,
        }
    }
}

static IMAGE_OPTIONS: OnceLock<Mutex<ImageOptionsState>> = OnceLock::new();
static IMAGE_START_AFTER_OPTIONS: AtomicBool = AtomicBool::new(false);

/// 图片压缩不再在 exe 旁边单独生成 `image-options.json`，而是写入用户目录下
/// 的统一配置 `%APPDATA%\FileToolbox-Rust\toolbox_config.json` 的 `compress` 分区。
fn app_settings_path() -> PathBuf {
    hash_config_dir().join("toolbox_config.json")
}

fn load_settings_object() -> serde_json::Map<String, serde_json::Value> {
    std::fs::read_to_string(app_settings_path())
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// 旧版图片压缩配置：优先读 exe 同级，也兼容用户目录里曾经生成过的文件。
fn legacy_image_options_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("image-options.json"));
        }
    }
    paths.push(hash_config_dir().join("image-options.json"));

    let mut unique: Vec<PathBuf> = Vec::new();
    for path in paths {
        if !unique.iter().any(|existing| existing == &path) {
            unique.push(path);
        }
    }
    unique
}

fn image_options_from_value(value: &serde_json::Value) -> Option<ImageOptionsState> {
    value.as_object()?;
    let defaults = ImageOptionsState::default();
    Some(ImageOptionsState {
        save_mode: value
            .get("save_mode")
            .and_then(serde_json::Value::as_i64)
            .map(|v| v as i32)
            .unwrap_or(defaults.save_mode),
        output_dir: value
            .get("output_dir")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&defaults.output_dir)
            .to_string(),
        enable_compress: value
            .get("enable_compress")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(defaults.enable_compress),
        keep_exif: value
            .get("keep_exif")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(defaults.keep_exif),
        encoder: value
            .get("encoder")
            .and_then(serde_json::Value::as_i64)
            .map(|v| v as i32)
            .unwrap_or(defaults.encoder),
        collect_failed: value
            .get("collect_failed")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(defaults.collect_failed),
        fail_dir: value
            .get("fail_dir")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&defaults.fail_dir)
            .to_string(),
        out_format: value
            .get("out_format")
            .and_then(serde_json::Value::as_i64)
            .map(|v| v as i32)
            .unwrap_or(defaults.out_format),
        quality: value
            .get("quality")
            .and_then(serde_json::Value::as_i64)
            .map(|v| v as i32)
            .unwrap_or(defaults.quality),
        multithread: value
            .get("multithread")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(defaults.multithread),
        remember: value
            .get("remember")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(defaults.remember),
        force: value
            .get("force")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(defaults.force),
        enable_log: if value
            .get("log_schema")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0)
            < 1
        {
            // 旧配置没有 log_schema：升级后第一次运行强制打开详细日志，
            // 避免用户历史配置里的 enable_log=false 把本轮排查能力关掉。
            true
        } else {
            value
                .get("enable_log")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(defaults.enable_log)
        },
    })
}

/// 返回（图片设置, 来源旧文件）。来源为空表示已经来自用户目录总配置。
fn load_image_options_with_source() -> (Option<ImageOptionsState>, Option<PathBuf>) {
    let settings = load_settings_object();
    if let Some(value) = settings.get("compress") {
        if let Some(state) = image_options_from_value(value) {
            return (Some(state), None);
        }
    }

    for path in legacy_image_options_paths() {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if let Some(state) = image_options_from_value(&value) {
            return (Some(state), Some(path));
        }
    }
    (None, None)
}

fn image_options_json(options: &ImageOptionsState) -> serde_json::Value {
    serde_json::json!({
        "save_mode": options.save_mode,
        "output_dir": options.output_dir,
        "enable_compress": options.enable_compress,
        "keep_exif": options.keep_exif,
        "encoder": options.encoder,
        "collect_failed": options.collect_failed,
        "fail_dir": options.fail_dir,
        "out_format": options.out_format,
        "quality": options.quality,
        "multithread": options.multithread,
        "remember": options.remember,
        "force": options.force,
        "enable_log": options.enable_log,
        "log_schema": 1,
    })
}

fn save_image_options(options: &ImageOptionsState) -> bool {
    let mut root = load_settings_object();
    root.insert("compress".into(), image_options_json(options));
    let value = serde_json::Value::Object(root);
    let Ok(text) = serde_json::to_string_pretty(&value) else {
        return false;
    };
    let path = app_settings_path();
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    if std::fs::write(&path, text).is_err() {
        return false;
    }

    // 合并成功后清掉旧的 exe 级配置，避免下次又读到旧值、也避免用户误以为它仍在生效。
    for legacy in legacy_image_options_paths() {
        if legacy != path {
            let _ = std::fs::remove_file(legacy);
        }
    }
    true
}

// ---------------------------------------------------------------------------
// ⑩ 音轨提取：常用提取目录管理与预约提取
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct AudioDirEntry {
    path: String,
    recursive: bool,
    keep_structure: bool,
    skip_existing: bool,
    /// 先把视频与 wav 移入各自所在目录的 tts/，再提取音频。
    move_to_tts: bool,
}

#[derive(Clone, Debug)]
struct AudioScheduleState {
    enabled: bool,
    /// 24 小时制 HH:MM，默认 01:00
    time: String,
    /// false = 单次（默认），true = 每日循环
    daily: bool,
    /// 下次触发时间（Unix 秒）；未启用时 None
    next_fire: Option<i64>,
}

impl Default for AudioScheduleState {
    fn default() -> Self {
        Self {
            enabled: false,
            time: "01:00".into(),
            daily: false,
            next_fire: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct AudioExtractConfig {
    dirs: Vec<AudioDirEntry>,
    schedule: AudioScheduleState,
}

static AE_CONFIG: OnceLock<Mutex<AudioExtractConfig>> = OnceLock::new();

fn ae_config() -> &'static Mutex<AudioExtractConfig> {
    AE_CONFIG.get_or_init(|| {
        let (loaded, had_legacy_schedule) = load_audio_config();
        if had_legacy_schedule {
            // 预约只对当前进程有效：启动时忽略并清理旧版本落盘的预约字段，
            // 避免其他实例或旧版本读取后误触发定时任务。
            let _ = save_audio_config(&loaded);
        }
        Mutex::new(loaded)
    })
}

fn parse_hhmm(text: &str) -> Option<(u32, u32)> {
    let cleaned = text.trim().replace('：', ":");
    let (hour, minute) = cleaned.split_once(':')?;
    let hour: u32 = hour.trim().parse().ok()?;
    let minute: u32 = minute.trim().parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

fn normalize_hhmm(hour: u32, minute: u32) -> String {
    format!("{hour:02}:{minute:02}")
}

fn local_ts(date: chrono::NaiveDate, hour: u32, minute: u32) -> i64 {
    use chrono::TimeZone;
    let naive = date
        .and_hms_opt(hour, minute, 0)
        .or_else(|| date.and_hms_opt(1, 0, 0))
        .unwrap();
    chrono::Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|value| value.timestamp())
        .unwrap_or_else(|| chrono::Local::now().timestamp())
}

/// 下一次到达 hour:minute 的时间戳：今天还没到就是今天，否则明天。
fn next_fire_ts(now: chrono::DateTime<chrono::Local>, hour: u32, minute: u32) -> i64 {
    let today = now.date_naive();
    let ts = local_ts(today, hour, minute);
    if ts > now.timestamp() {
        ts
    } else {
        local_ts(today + chrono::Duration::days(1), hour, minute)
    }
}

fn format_local_ts(ts: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|value| value.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".into())
}

fn audio_config_from_settings(
    settings: &serde_json::Map<String, serde_json::Value>,
) -> (AudioExtractConfig, bool) {
    let Some(value) = settings.get("audio_extract") else {
        return (AudioExtractConfig::default(), false);
    };
    let mut config = AudioExtractConfig::default();
    if let Some(dirs) = value.get("dirs").and_then(|item| item.as_array()) {
        for item in dirs {
            let Some(path) = item.get("path").and_then(|value| value.as_str()) else {
                continue;
            };
            let path = path.trim();
            if path.is_empty() {
                continue;
            }
            let entry = AudioDirEntry {
                path: path.to_string(),
                recursive: item.get("recursive").and_then(|v| v.as_bool()).unwrap_or(true),
                keep_structure: item
                    .get("keep_structure")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
                skip_existing: item
                    .get("skip_existing")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
                move_to_tts: item
                    .get("move_to_tts")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            };
            if !config.dirs.iter().any(|existing| {
                hash_path_key(Path::new(&existing.path)) == hash_path_key(Path::new(&entry.path))
            }) {
                config.dirs.push(entry);
            }
        }
    }
    // 预约状态只保存在当前进程内存，不从配置恢复；schedule 仅用于清理旧版本遗留字段。
    let had_legacy_schedule = value.get("schedule").is_some();
    (config, had_legacy_schedule)
}

fn load_audio_config() -> (AudioExtractConfig, bool) {
    audio_config_from_settings(&load_settings_object())
}

fn audio_config_section(config: &AudioExtractConfig) -> serde_json::Value {
    let dirs: Vec<serde_json::Value> = config
        .dirs
        .iter()
        .map(|entry| {
            serde_json::json!({
                "path": entry.path,
                "recursive": entry.recursive,
                "keep_structure": entry.keep_structure,
                "skip_existing": entry.skip_existing,
                "move_to_tts": entry.move_to_tts,
            })
        })
        .collect();
    // 只持久化常用目录，不保存预约状态：关闭程序后预约随之失效。
    serde_json::json!({ "dirs": dirs })
}

fn save_audio_config(config: &AudioExtractConfig) -> bool {
    let section = audio_config_section(config);
    let mut root = load_settings_object();
    root.insert("audio_extract".into(), section);
    let value = serde_json::Value::Object(root);
    let Ok(text) = serde_json::to_string_pretty(&value) else {
        return false;
    };
    let path = app_settings_path();
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    std::fs::write(&path, text).is_ok()
}

fn audio_schedule_status_text(schedule: &AudioScheduleState) -> String {
    if !schedule.enabled {
        return "未预约".into();
    }
    let mode = if schedule.daily { "每日" } else { "单次" };
    match schedule.next_fire {
        Some(ts) => format!(
            "已预约：{mode} {}（下次 {}，仅当前窗口）",
            schedule.time,
            format_local_ts(ts)
        ),
        None => format!("已预约：{mode} {}（仅当前窗口）", schedule.time),
    }
}

fn refresh_ae_schedule_ui(ui: &AppWindow, schedule: &AudioScheduleState) {
    ui.set_ae_schedule_on(schedule.enabled);
    ui.set_ae_schedule_time(schedule.time.clone().into());
    ui.set_ae_schedule_mode(if schedule.daily { 1 } else { 0 });
    ui.set_ae_schedule_status(audio_schedule_status_text(schedule).into());
}

fn refresh_ae_dirs(ui: &AppWindow, dirs: &[AudioDirEntry]) {
    let rows: Vec<AudioDirRow> = dirs
        .iter()
        .map(|entry| AudioDirRow {
            path: entry.path.clone().into(),
            recursive: entry.recursive,
            keep: entry.keep_structure,
            skip: entry.skip_existing,
            move_tts: entry.move_to_tts,
        })
        .collect();
    ui.set_ae_dirs(ModelRc::new(VecModel::from(rows)));
    let tts_count = dirs.iter().filter(|entry| entry.move_to_tts).count();
    ui.set_ae_dirs_summary(if tts_count > 0 {
        format!("共 {} 个常用目录（{} 个移动到tts）", dirs.len(), tts_count).into()
    } else {
        format!("共 {} 个常用目录", dirs.len()).into()
    });
    let label = |entry: &AudioDirEntry| {
        if entry.move_to_tts {
            format!("{} [tts]", entry.path)
        } else {
            entry.path.clone()
        }
    };
    let preview = if dirs.is_empty() {
        "暂无常用目录，点击「管理常用目录…」添加。".to_string()
    } else if dirs.len() <= 2 {
        dirs.iter().map(label).collect::<Vec<_>>().join(" · ")
    } else {
        format!("{} · {} 等 {} 个", label(&dirs[0]), label(&dirs[1]), dirs.len())
    };
    ui.set_ae_dirs_preview(preview.into());
}

fn refresh_ae_ui(ui: &AppWindow) {
    let config = ae_config().lock().unwrap().clone();
    refresh_ae_dirs(ui, &config.dirs);
    refresh_ae_schedule_ui(ui, &config.schedule);
}

/// 把一个目录加入常用提取列表：新目录默认继承当前页面的递归 / 保持目录 / 跳过已有勾选。
fn add_audio_dir_entry(ui: &AppWindow, raw: &str) {
    if ui.get_tool_running() {
        return;
    }
    let Some(path) = raw_path(raw) else {
        ui.set_tool_status("请先填写或选择要添加的目录路径。".into());
        ui.set_ae_dirs_message("请先填写或选择要添加的目录路径。".into());
        ui.set_ae_dirs_message_kind(2);
        return;
    };
    let stored = path.to_string_lossy().to_string();
    let exists = path.is_dir();
    let mut added = false;
    let total;
    let mut duplicated = false;
    {
        let mut config = ae_config().lock().unwrap();
        let key = hash_path_key(&path);
        if config
            .dirs
            .iter()
            .any(|entry| hash_path_key(Path::new(&entry.path)) == key)
        {
            duplicated = true;
            total = config.dirs.len();
        } else {
            config.dirs.push(AudioDirEntry {
                path: stored.clone(),
                recursive: ui.get_tool_check1(),
                keep_structure: ui.get_tool_check2(),
                skip_existing: ui.get_tool_check3(),
                move_to_tts: ui.get_tool_check4(),
            });
            total = config.dirs.len();
            let _ = save_audio_config(&config);
            added = true;
        }
    }
    if duplicated {
        ui.set_tool_status(format!("该目录已在常用列表中：{stored}").into());
        ui.set_ae_dirs_message(format!("该目录已在常用列表中：{stored}").into());
        ui.set_ae_dirs_message_kind(2);
        return;
    }
    if added {
        let snapshot = ae_config().lock().unwrap().dirs.clone();
        refresh_ae_dirs(ui, &snapshot);
        ui.set_ae_dir_input("".into());
        if exists {
            ui.set_tool_status(format!("已添加常用提取目录：{stored}，共 {total} 个。").into());
            ui.set_ae_dirs_message(format!("已添加：{stored}").into());
            ui.set_ae_dirs_message_kind(1);
        } else {
            ui.set_tool_status(format!("已添加常用提取目录（当前路径不存在，提取时会自动跳过），共 {total} 个。").into());
            ui.set_ae_dirs_message(format!("已添加，但当前路径不存在，提取时会自动跳过：{stored}").into());
            ui.set_ae_dirs_message_kind(2);
        }
    }
}

/// 把页面的全局选项 + 常用目录快照交给后台批量提取（一键提取 / 预约提取共用）。
fn start_audio_batch(
    weak: &slint::Weak<AppWindow>,
    entries: Vec<AudioDirEntry>,
    trigger_label: &str,
    notify: bool,
) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    if ui.get_tool_running() {
        return;
    }
    if entries.is_empty() {
        let message = "常用提取目录为空，请先添加目录。";
        ui.set_tool_status(message.into());
        push_tool_log(weak, format!("⚠ {message}"), 2);
        if notify {
            show_error(message);
        }
        return;
    }
    let raw_output = ui.get_tool_output().to_string();
    let output = raw_path(&raw_output);
    let has_dest = output.is_some();
    let dest = output.unwrap_or_default();
    let container = if ui.get_tool_select() == 1 { "mka" } else { "auto" };
    let threads = ui.get_tool_number().clamp(1, 16) as usize;
    let exts = ui.get_tool_text().to_string();
    let tasks: Vec<audio_extract::BatchTask> = entries
        .iter()
        .map(|entry| audio_extract::BatchTask {
            source: PathBuf::from(entry.path.clone()),
            recursive: entry.recursive,
            keep_structure: entry.keep_structure,
            skip_existing: entry.skip_existing,
            move_to_tts: entry.move_to_tts,
        })
        .collect();
    let task_count = tasks.len();
    let output_note = if has_dest {
        raw_output.trim().to_string()
    } else {
        "各视频所在目录".to_string()
    };
    let batch = audio_extract::BatchOptions {
        dest,
        exts,
        container: container.to_string(),
        per_video_dir: !has_dest,
        threads,
        tasks,
    };

    ui.set_tool_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    ui.set_tool_running(true);
    ui.set_tool_status(format!("{trigger_label}：正在提取 {task_count} 个常用目录…").into());
    ui.set_tool_progress(0);
    ui.set_tool_progress_text("0%".into());
    push_tool_log(
        weak,
        format!(
            "开始{trigger_label}：{task_count} 个常用目录，线程 {threads}，容器 {container}，输出：{output_note}"
        ),
        0,
    );
    let progress_worker = weak.clone();
    tools::set_progress_hook(Some(Box::new(move |done, total| {
        let percent = if total == 0 {
            0
        } else {
            ((done as f64 / total as f64) * 100.0).round() as i32
        };
        let text = format!("{done}/{total}（{percent}%）");
        let worker = progress_worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker.upgrade() {
                ui.set_tool_progress(percent.clamp(0, 100));
                ui.set_tool_progress_text(text.into());
            }
        });
    })));

    let worker = weak.clone();
    let label = trigger_label.to_string();
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let logger = worker.clone();
        let mut log = move |message: String, level: u8| push_tool_log(&logger, message, level as i32);
        let report = |done: usize, total: usize| tools::report_progress(done, total);
        let result = audio_extract::run_batch(batch, &mut log, &report);
        tools::set_progress_hook(None);
        let succeeded = result.is_ok();
        let status = match result {
            Ok(batch_summary) => {
                let mut text = format!(
                    "{}完成（{} 个有效目录）：提取 {} 个，跳过 {} 个，无音轨 {} 个，失败 {} 个",
                    label,
                    batch_summary.ran_dirs,
                    batch_summary.summary.ok,
                    batch_summary.summary.skip,
                    batch_summary.summary.noaudio,
                    batch_summary.summary.fail
                );
                if batch_summary.summary.moved > 0 || batch_summary.summary.move_ignored > 0 {
                    text.push_str(&format!(
                        "；移动到tts {} 个，占用/同名忽略 {} 个",
                        batch_summary.summary.moved, batch_summary.summary.move_ignored
                    ));
                }
                if batch_summary.skipped_dirs > 0 {
                    text.push_str(&format!(
                        "；自动跳过不存在路径 {} 个",
                        batch_summary.skipped_dirs
                    ));
                }
                text
            }
            Err(message) => {
                push_tool_log(&worker, format!("处理失败：{message}"), 2);
                format!("{label}失败：{message}")
            }
        };
        push_tool_log(
            &worker,
            format!(
                "处理结束：耗时 {:.2} 秒；结果：{status}",
                started.elapsed().as_secs_f64()
            ),
            if succeeded { 0 } else { 2 },
        );
        let worker = worker.clone();
        let label_succeeded = succeeded;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = worker.upgrade() else {
                return;
            };
            ui.set_tool_status(status.clone().into());
            ui.set_tool_running(false);
            if label_succeeded {
                ui.set_tool_progress(100);
                ui.set_tool_progress_text("完成".into());
                if notify {
                    show_info("完成", &format!("{status}\n详情见日志。"));
                }
            } else if notify {
                show_error(&status);
            }
        });
    });
}

/// 预约提取定时检查（由主线程 Timer 每 15 秒调用）。
fn audio_schedule_tick(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    let now = chrono::Local::now().timestamp();
    let due = {
        let config = ae_config().lock().unwrap();
        let schedule = &config.schedule;
        if schedule.enabled && schedule.next_fire.is_some_and(|ts| now >= ts) {
            Some((schedule.daily, schedule.time.clone()))
        } else {
            None
        }
    };
    let Some((daily, time)) = due else {
        return;
    };
    // 其它任务占着全局运行位：保持原 next_fire，下一个 tick 再试。
    if ui.get_tool_running() {
        return;
    }
    let (hour, minute) = parse_hhmm(&time).unwrap_or((1, 0));
    let schedule_snapshot = {
        let mut config = ae_config().lock().unwrap();
        if daily {
            config.schedule.next_fire = Some(next_fire_ts(chrono::Local::now(), hour, minute));
        } else {
            config.schedule.enabled = false;
            config.schedule.next_fire = None;
        }
        let snapshot = config.schedule.clone();
        // 预约状态只存在于当前进程内存，不写回配置；关闭本程序后自然失效。
        snapshot
    };
    refresh_ae_schedule_ui(&ui, &schedule_snapshot);
    let mode = if daily { "每日" } else { "单次" };
    push_tool_log(weak, format!("⏰ 预约提取触发（{mode} {time}）"), 0);
    let entries = ae_config().lock().unwrap().dirs.clone();
    if entries.is_empty() {
        push_tool_log(weak, "⚠ 常用提取目录为空，本次预约已跳过。", 2);
        ui.set_tool_status("预约提取已跳过：常用提取目录为空。".into());
        return;
    }
    start_audio_batch(
        weak,
        entries,
        &format!("预约提取（{mode} {time}）"),
        false,
    );
}

fn image_options() -> &'static Mutex<ImageOptionsState> {
    IMAGE_OPTIONS.get_or_init(|| {
        let (loaded, legacy) = load_image_options_with_source();
        let state = loaded.unwrap_or_default();
        // 首次升级读到旧 image-options.json 时，自动并入用户目录总配置；
        // remember=false 表示用户不想记住本次设置，不强行写盘。
        if legacy.is_some() && state.remember {
            let _ = save_image_options(&state);
        }
        Mutex::new(state)
    })
}

fn image_states() -> &'static Mutex<HashMap<PathBuf, String>> {
    IMAGE_STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Clone, Default)]
struct ImageResultInfo {
    quality: Option<u8>,
    before: Option<u64>,
    after: Option<u64>,
    category: i32,
}

/// ⑬ 图片列表的轻量元信息：文件大小、像素尺寸、源 JPEG 质量。
/// 这些字段都要读文件，不能放在 UI 线程里逐张探测。
#[derive(Clone, Default)]
struct ImageMetaInfo {
    size: Option<u64>,
    dimensions: Option<(u32, u32)>,
    quality: Option<u8>,
}

static IMAGE_META: OnceLock<Mutex<HashMap<PathBuf, ImageMetaInfo>>> = OnceLock::new();
static IMAGE_META_PROBING: AtomicBool = AtomicBool::new(false);

fn image_meta() -> &'static Mutex<HashMap<PathBuf, ImageMetaInfo>> {
    IMAGE_META.get_or_init(|| Mutex::new(HashMap::new()))
}

static IMAGE_RESULTS: OnceLock<Mutex<HashMap<PathBuf, ImageResultInfo>>> = OnceLock::new();

fn image_results() -> &'static Mutex<HashMap<PathBuf, ImageResultInfo>> {
    IMAGE_RESULTS.get_or_init(|| Mutex::new(HashMap::new()))
}
/// ⑨ 视频合并：资源管理器拖入逐文件事件先攒批。
static MERGE_DROP_PENDING: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
static MERGE_DROP_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// ⑬ 图片压缩：资源管理器拖入逐文件事件先攒批。
static IMAGE_DROP_PENDING: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
/// 同一批拖入只允许一个攒批线程，避免几百个文件各起一个线程造成 UI 卡顿。
static IMAGE_DROP_TIMER_ACTIVE: AtomicBool = AtomicBool::new(false);
/// ⑧ 编码器探测结果（启动时后台跑一次，NVENC/QSV 需要真跑 0.2 秒验证）。
static ENCODER_SET: OnceLock<Mutex<Option<encode::EncoderSet>>> = OnceLock::new();
/// ⑧ 视频压制停止开关：每批开始前清零，用户点「停止」时置位。
static VC_STOP: OnceLock<AtomicBool> = OnceLock::new();
/// 用户是否手动改过并发：改过之后不再按显存直通自动重置默认值。
static VC_CONCURRENCY_TOUCHED: AtomicBool = AtomicBool::new(false);
/// 正在跨编码格式套用自定义预设：编码格式变化回调会优先消费这份参数，
/// 避免 Slint 的异步回调在套用后再按默认值重置质量 / preset。
static VC_PENDING_PRESET: OnceLock<Mutex<Option<VideoPreset>>> = OnceLock::new();

/// ⑧ 自定义模式保存的编码预设：编码格式 + 质量 + preset。
#[derive(Clone)]
struct VideoPreset {
    name: String,
    codec: i32,
    quality: i32,
    preset: String,
}

static VIDEO_PRESETS: OnceLock<Mutex<Vec<VideoPreset>>> = OnceLock::new();

fn encode_presets_path() -> PathBuf {
    hash_config_dir().join("encode_presets.json")
}

fn load_video_presets() -> Vec<VideoPreset> {
    let Ok(text) = fs::read_to_string(encode_presets_path()) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    let mut presets: Vec<VideoPreset> = Vec::new();
    for item in items {
        let Some(name) = item.get("name").and_then(|value| value.as_str()) else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let Some(codec) = item.get("codec").and_then(|value| value.as_i64()) else {
            continue;
        };
        let Some(quality) = item.get("quality").and_then(|value| value.as_i64()) else {
            continue;
        };
        let Some(preset) = item.get("preset").and_then(|value| value.as_str()) else {
            continue;
        };
        let preset = preset.trim();
        if !matches!(codec, 0 | 1) || !(0..=63).contains(&quality) || preset.is_empty() {
            continue;
        }
        if presets.iter().any(|saved| {
            saved.codec == codec as i32
                && saved.quality == quality as i32
                && saved.preset == preset
        }) {
            continue;
        }
        presets.push(VideoPreset {
            name: name.to_string(),
            codec: codec as i32,
            quality: quality as i32,
            preset: preset.to_string(),
        });
    }
    presets
}

fn save_video_presets(presets: &[VideoPreset]) -> Result<(), String> {
    let array: Vec<serde_json::Value> = presets
        .iter()
        .map(|preset| {
            serde_json::json!({
                "name": preset.name.as_str(),
                "codec": preset.codec,
                "quality": preset.quality,
                "preset": preset.preset.as_str(),
            })
        })
        .collect();
    let text = serde_json::to_string_pretty(&serde_json::Value::Array(array))
        .map_err(|error| format!("序列化视频预设失败：{error}"))?;
    fs::create_dir_all(hash_config_dir())
        .map_err(|error| format!("创建配置目录失败：{error}"))?;
    fs::write(encode_presets_path(), text)
        .map_err(|error| format!("保存视频预设失败：{error}"))
}

fn video_presets() -> &'static Mutex<Vec<VideoPreset>> {
    VIDEO_PRESETS.get_or_init(|| Mutex::new(load_video_presets()))
}

fn vc_pending_preset() -> &'static Mutex<Option<VideoPreset>> {
    VC_PENDING_PRESET.get_or_init(|| Mutex::new(None))
}

fn refresh_video_preset_list(ui: &AppWindow) {
    let names: Vec<slint::SharedString> = {
        let presets = video_presets().lock().unwrap();
        presets
            .iter()
            .map(|preset| preset.name.as_str().into())
            .collect()
    };
    let len = names.len() as i32;
    ui.set_vc_saved_preset_names(ModelRc::new(VecModel::from(names)));
    if len == 0 {
        ui.set_vc_saved_preset_index(0);
    } else {
        ui.set_vc_saved_preset_index(ui.get_vc_saved_preset_index().clamp(0, len - 1));
    }
}

fn vc_stop() -> &'static AtomicBool {
    VC_STOP.get_or_init(|| AtomicBool::new(false))
}

/// 目录输入框在窗口中的绝对矩形（逻辑像素），用于原生拖放命中测试。
#[derive(Clone, Copy)]
struct PathDropField {
    page: i32,
    field: i32,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

static PATH_DROP_FIELDS: OnceLock<Mutex<Vec<PathDropField>>> = OnceLock::new();

/// 每个工具页各自记住源目录 / 输出目录，切页不再互相串。
static TOOL_DIRS: OnceLock<Mutex<HashMap<i32, (String, String)>>> = OnceLock::new();
static LAST_TOOL_PAGE: AtomicI32 = AtomicI32::new(-1);

fn tool_dirs() -> &'static Mutex<HashMap<i32, (String, String)>> {
    TOOL_DIRS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn save_current_tool_dirs(ui: &AppWindow, page: i32) {
    if page < 0 {
        return;
    }
    let entry = (
        ui.get_tool_source().to_string(),
        ui.get_tool_output().to_string(),
    );
    tool_dirs().lock().unwrap().insert(page, entry);
}

fn load_tool_dirs(ui: &AppWindow, page: i32) {
    let entry = tool_dirs()
        .lock()
        .unwrap()
        .get(&page)
        .cloned()
        .unwrap_or_default();
    ui.set_tool_source(entry.0.into());
    ui.set_tool_output(entry.1.into());
}

fn path_drop_fields() -> &'static Mutex<Vec<PathDropField>> {
    PATH_DROP_FIELDS.get_or_init(|| Mutex::new(Vec::new()))
}

fn path_drop_field_at(page: i32, x: f32, y: f32) -> Option<i32> {
    let fields = path_drop_fields().lock().unwrap();
    fields.iter().rev().find(|field| {
        field.page == page
            && x >= field.x
            && x <= field.x + field.width
            && y >= field.y
            && y <= field.y + field.height
    }).map(|field| field.field)
}

/// 处理一次文件 / 目录拖落：先按落点找路径输入框，找不到再走各页面的批量导入。
fn handle_dropped_path(ui: &AppWindow, path: PathBuf, x: Option<(f32, f32)>) {
    let page = ui.get_current_page();
    // 先看是否落在路径输入框上：目录页只填目录，⑳/㉑ 的源框也接受文件。
    if path.is_dir() || ((page == 19 || page == 20) && path.is_file()) {
        if let Some((px, py)) = x {
            if let Some(field) = path_drop_field_at(page, px, py) {
                if apply_path_field_drop(ui, field, &path) {
                    return;
                }
            }
        }
    }
    match page {
        6 => queue_dropped_item(&ui.as_weak(), path),
        7 => queue_dropped_video(&ui.as_weak(), path),
        8 => queue_dropped_merge(&ui.as_weak(), path),
        13 => queue_dropped_image(&ui.as_weak(), path),
        19 | 20 => {
            if path.is_dir() {
                if page == 19 {
                    apply_path_field_drop(ui, 1, &path);
                } else {
                    apply_path_field_drop(ui, 2, &path);
                }
            }
        }
        _ => {}
    }
}

#[derive(Clone, Default)]
struct VideoRowState {
    meta: Option<encode::VideoMeta>,
    /// 列表页同一次 ffprobe 读到的压制参数，开始压制时直接复用。
    info: Option<encode::MediaInfo>,
    probed: bool,
    status: String,
    progress: i32,
}

fn video_items() -> &'static Mutex<Vec<PathBuf>> {
    VIDEO_ITEMS.get_or_init(|| Mutex::new(Vec::new()))
}

fn video_states() -> &'static Mutex<HashMap<PathBuf, VideoRowState>> {
    VIDEO_STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn video_selected() -> &'static Mutex<HashSet<PathBuf>> {
    VIDEO_SELECTED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn video_drop_pending() -> &'static Mutex<Vec<PathBuf>> {
    VIDEO_DROP_PENDING.get_or_init(|| Mutex::new(Vec::new()))
}

fn merge_drop_pending() -> &'static Mutex<Vec<PathBuf>> {
    MERGE_DROP_PENDING.get_or_init(|| Mutex::new(Vec::new()))
}

fn image_drop_pending() -> &'static Mutex<Vec<PathBuf>> {
    IMAGE_DROP_PENDING.get_or_init(|| Mutex::new(Vec::new()))
}

fn video_items_snapshot() -> Vec<PathBuf> {
    video_items().lock().unwrap().clone()
}

fn tool_images() -> &'static Mutex<Vec<PathBuf>> {
    TOOL_IMAGES.get_or_init(|| Mutex::new(Vec::new()))
}

fn image_items_snapshot() -> Vec<PathBuf> {
    tool_images().lock().unwrap().clone()
}

/// 把新图片并入待处理列表。用一次性 HashSet 去重，避免以前对每个新文件
/// 都 `all.iter().any(...)` 的 O(n²) 比较；图片多时那会在 UI 线程卡死。
fn append_image_items(files: &[PathBuf]) -> usize {
    let mut all = tool_images().lock().unwrap();
    let mut existing: HashSet<String> = all
        .iter()
        .map(|path| path.to_string_lossy().to_lowercase())
        .collect();
    let mut added = 0usize;
    let mut states = image_states().lock().unwrap();
    for path in files {
        if existing.insert(path.to_string_lossy().to_lowercase()) {
            states.insert(path.clone(), "待压缩".into());
            all.push(path.clone());
            added += 1;
        }
    }
    drop(states);
    if added > 0 {
        all.sort_by_cached_key(|path| fsops::natural_key(&path.to_string_lossy()));
    }
    added
}

fn short_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1_048_576 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    }
}

/// 读取单张图片的轻量元信息。只允许后台线程调用，避免在 UI 线程读盘。
fn probe_image_meta(path: &Path) -> ImageMetaInfo {
    let size = fs::metadata(path).ok().map(|meta| meta.len());
    let dimensions = image::ImageReader::open(path)
        .ok()
        .and_then(|reader| reader.into_dimensions().ok());
    let quality = image_compress::estimate_jpeg_quality(path);
    ImageMetaInfo {
        size,
        dimensions,
        quality,
    }
}

/// 后台补齐列表里还没有探测过的图片元信息。
/// 只允许一个探测线程；探测期间新增的文件会在下一次刷新时继续补。
fn ensure_image_meta_probe(weak: slint::Weak<AppWindow>) {
    // 压缩期间不再排队读网络盘：测尺寸/质量会额外开 2–3 个句柄，和 8 路压缩抢 SMB。
    if weak
        .upgrade()
        .map(|ui| ui.get_tool_running())
        .unwrap_or(false)
    {
        return;
    }
    let missing: Vec<PathBuf> = {
        let files = image_items_snapshot();
        let meta = image_meta().lock().unwrap();
        files
            .into_iter()
            .filter(|path| !meta.contains_key(path))
            .collect()
    };
    if missing.is_empty() || IMAGE_META_PROBING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let probed: Vec<(PathBuf, ImageMetaInfo)> = missing
            .into_iter()
            .map(|path| {
                let info = probe_image_meta(&path);
                (path, info)
            })
            .collect();
        {
            let mut meta = image_meta().lock().unwrap();
            for (path, info) in probed {
                meta.insert(path, info);
            }
        }
        IMAGE_META_PROBING.store(false, Ordering::SeqCst);
        let worker = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker.upgrade() {
                refresh_image_list(&ui);
            }
        });
    });
}

/// 图片列表：文件名 / 路径 / 大小 / 量化质量 / 压缩后大小 / 节省 / 状态。
fn build_image_rows(files: &[PathBuf]) -> Vec<ImageItem> {
    let results = image_results().lock().unwrap().clone();
    let meta_map = image_meta().lock().unwrap().clone();
    let states = image_states().lock().unwrap().clone();
    files
        .iter()
        .map(|path| {
            let name = path
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_else(|| path.display().to_string());
            let format = path
                .extension()
                .map(|value| value.to_string_lossy().to_uppercase())
                .unwrap_or_else(|| "—".into());
            let info = results.get(path).cloned().unwrap_or_default();
            let meta = meta_map.get(path);
            let before = info
                .before
                .or_else(|| meta.and_then(|value| value.size))
                .unwrap_or(0);
            let size = if before > 0 { short_size(before) } else { String::new() };
            let resolution = meta
                .and_then(|value| value.dimensions)
                .map(|(width, height)| format!("{width}×{height}"))
                .unwrap_or_else(|| {
                    if meta.is_some() {
                        "读取失败".into()
                    } else {
                        "读取中…".into()
                    }
                });
            let source_quality = info.quality.or_else(|| meta.and_then(|value| value.quality));
            let quality = source_quality
                .map(|value| value.to_string())
                .unwrap_or_else(|| "—".into());
            let after_size = info
                .after
                .map(short_size)
                .unwrap_or_else(|| "—".into());
            let saved = match info.category {
                1 => info.after.map(|after| {
                    if before > 0 && after <= before {
                        format!("-{:.1}%", (1.0 - after as f64 / before as f64) * 100.0)
                    } else {
                        "—".to_string()
                    }
                }).unwrap_or_else(|| "—".to_string()),
                2 => info.after.map(|after| {
                    if after > before && before > 0 {
                        format!("+{:.1}%", (after as f64 / before as f64 - 1.0) * 100.0)
                    } else {
                        "—".to_string()
                    }
                }).unwrap_or_else(|| "—".to_string()),
                3 => "—".to_string(),
                4 => "跳过·动图".to_string(),
                5 => "跳过·只读".to_string(),
                6 => "失败".to_string(),
                _ => "—".to_string(),
            };
            let category = info.category;
            ImageItem {
                path: path.to_string_lossy().to_string().into(),
                name: name.into(),
                dir: path
                    .parent()
                    .map(|parent| parent.to_string_lossy().to_string())
                    .unwrap_or_default()
                    .into(),
                resolution: resolution.into(),
                format: format.into(),
                size: size.into(),
                status: states
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| "待压缩".into())
                    .into(),
                quality: quality.into(),
                after_size: after_size.into(),
                saved: saved.into(),
                category,
            }
        })
        .collect()
}

/// ⑬ 底部结果筛选是否命中：0=全部，1..6=对应 category，7=未处理（category==0）。
fn image_filter_matches(category: i32, filter: i32) -> bool {
    match filter {
        1..=6 => category == filter,
        7 => category == 0,
        _ => true,
    }
}

/// 当前筛选下界面上可见的文件路径（顺序与列表行一致），用于把行索引映射回原列表。
fn image_visible_files(ui: &AppWindow) -> Vec<PathBuf> {
    let files = image_items_snapshot();
    let filter = ui.get_image_filter();
    if filter == 0 {
        return files;
    }
    let results = image_results().lock().unwrap();
    files
        .into_iter()
        .filter(|path| {
            let category = results.get(path).map(|info| info.category).unwrap_or(0);
            image_filter_matches(category, filter)
        })
        .collect()
}

fn refresh_image_list(ui: &AppWindow) {
    let files = image_items_snapshot();
    let filter = ui.get_image_filter();
    let all_rows = build_image_rows(&files);
    let results = image_results().lock().unwrap();
    let mut counts = [0usize; 7];
    for path in &files {
        let category = results.get(path).map(|info| info.category).unwrap_or(0);
        counts[category.clamp(0, 6) as usize] += 1;
    }
    drop(results);
    // 只把当前筛选命中的行推给界面：避免在 Slint 里用空占位行隐藏，筛完后不留缺口。
    let rows: Vec<ImageItem> = all_rows
        .into_iter()
        .filter(|row| image_filter_matches(row.category, filter))
        .collect();
    let done = files.len().saturating_sub(counts[0]);
    let total = files.len();
    ui.set_tool_image_items(ModelRc::new(VecModel::from(rows)));
    ui.set_tool_image_summary(format!("共 {total} 张图片").into());
    ui.set_image_stat_total(total as i32);
    ui.set_image_stat_done(done as i32);
    ui.set_image_stat_pending(counts[0] as i32);
    ui.set_image_stat_success(counts[1] as i32);
    ui.set_image_stat_bigger(counts[2] as i32);
    ui.set_image_stat_passed(counts[3] as i32);
    ui.set_image_stat_animated(counts[4] as i32);
    ui.set_image_stat_readonly(counts[5] as i32);
    ui.set_image_stat_failed(counts[6] as i32);
    ui.set_image_summary(
        format!(
            "全部 {} 张 · 已处理 {} · 未处理 {}",
            total,
            done,
            total.saturating_sub(done)
        )
        .into(),
    );
    ensure_image_meta_probe(ui.as_weak());
}

/// ⑬ 拖入 / 添加图片：文件直接收，文件夹按「递归子目录」勾选展开。
///
/// 映射盘 / UNC 上每个 `metadata` 都是一次网络往返；旧实现把这一步放在 UI
/// 线程，一次拖入上百张图就会「未响应」。这里把类型判断和目录展开全部放到
/// 后台线程，UI 只负责亮起「正在读取」并接收最终列表。
fn add_image_paths(weak: &slint::Weak<AppWindow>, paths: Vec<PathBuf>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_tool_running() || ui.get_tool_image_loading() {
        return;
    }
    ui.set_tool_image_loading(true);
    ui.set_tool_image_loading_text("正在读取图片信息…".into());
    let worker = weak.clone();
    let log_enabled = ui.get_image_enable_log();
    let path_count = paths.len();
    std::thread::spawn(move || {
        let import_started = std::time::Instant::now();
        if log_enabled {
            image_compress::diag_log(format!(
                "[import] start paths={path_count} log={}",
                image_compress::compressor_log_file().display()
            ));
        }
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        let mut ignored = 0usize;
        for path in paths {
            if log_enabled {
                image_compress::diag_log(format!("[import] metadata start path={}", path.display()));
            }
            let metadata_started = std::time::Instant::now();
            let metadata = fs::metadata(&path);
            if log_enabled {
                image_compress::diag_log(format!(
                    "[import] metadata path={} result={} elapsed={:.1}ms",
                    path.display(),
                    match &metadata {
                        Ok(meta) if meta.is_file() => "file".to_string(),
                        Ok(_) => "dir".to_string(),
                        Err(error) => format!("error={error}"),
                    },
                    metadata_started.elapsed().as_secs_f64() * 1000.0
                ));
            }
            match metadata {
                Ok(meta) if meta.is_file() => {
                    if image_compress::is_image_file(&path) {
                        files.push(path);
                    } else {
                        ignored += 1;
                    }
                }
                Ok(meta) if meta.is_dir() => dirs.push(path),
                _ => ignored += 1,
            }
        }
        let recursive = true; // 文件夹一律遍历子文件夹（用户要求）。
        let mut found = files;
        let mut skipped = ignored;
        for dir in dirs {
            let collect_started = std::time::Instant::now();
            if log_enabled {
                image_compress::diag_log(format!("[import] collect start dir={}", dir.display()));
            }
            match image_compress::collect_images(&dir, recursive) {
                Ok(mut list) => {
                    if log_enabled {
                        image_compress::diag_log(format!(
                            "[import] collect dir={} found={} elapsed={:.1}ms",
                            dir.display(),
                            list.len(),
                            collect_started.elapsed().as_secs_f64() * 1000.0
                        ));
                    }
                    found.append(&mut list);
                }
                Err(error) => {
                    skipped += 1;
                    if log_enabled {
                        image_compress::diag_log(format!(
                            "[import] collect FAILED dir={} error={error} elapsed={:.1}ms",
                            dir.display(),
                            collect_started.elapsed().as_secs_f64() * 1000.0
                        ));
                    }
                }
            }
        }
        if log_enabled {
            image_compress::diag_log(format!(
                "[import] done found={} ignored={} elapsed={:.1}ms",
                found.len(),
                skipped,
                import_started.elapsed().as_secs_f64() * 1000.0
            ));
        }
        let worker_ui = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker_ui.upgrade() {
                let added = append_image_items(&found);
                ui.set_tool_image_loading(false);
                ui.set_tool_image_loading_text("".into());
                refresh_image_list(&ui);
                let count = image_items_snapshot().len();
                if added == 0 {
                    ui.set_tool_status(
                        format!("没有新增图片（忽略 {skipped} 个非图片/无效项）；当前共 {count} 张。").into(),
                    );
                } else {
                    ui.set_tool_status(
                        format!("已添加 {added} 张；当前共 {count} 张，点「一键压缩」（忽略 {skipped} 个非图片/无效项）。").into(),
                    );
                }
            }
        });
    });
}

/// 去重后按路径自然排序，把列表写回界面（合并媒体信息 / 状态 / 勾选）。
fn refresh_video_list(ui: &AppWindow) {
    let mut items = video_items().lock().unwrap();
    items.sort_by(|a, b| fsops::natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    items.dedup_by(|a, b| a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()));
    let selected = video_selected().lock().unwrap().clone();
    let states = video_states().lock().unwrap().clone();
    let rows: Vec<VideoItem> = items
        .iter()
        .map(|path| {
            let state = states.get(path).cloned().unwrap_or_default();
            let meta = state.meta.as_ref();
            let status = if !state.status.is_empty() {
                state.status.clone()
            } else if !state.probed {
                "读取信息…".to_string()
            } else if meta.is_some() {
                "待压制".to_string()
            } else {
                "无法读取信息".to_string()
            };
            let status_kind = if status.starts_with("完成") {
                1
            } else if status.starts_with("失败") || status.starts_with("无法读取") {
                2
            } else if status.starts_with("压制中") {
                3
            } else if status.starts_with("变大") {
                4
            } else {
                0
            };
            let busy = status.starts_with("压制中");
            let queued = status == "排队中";
            VideoItem {
                path: path.to_string_lossy().to_string().into(),
                name: path
                    .file_name()
                    .map(|value| value.to_string_lossy().to_string())
                    .unwrap_or_default()
                    .into(),
                dir: path
                    .parent()
                    .map(|value| value.to_string_lossy().to_string())
                    .unwrap_or_default()
                    .into(),
                duration: meta
                    .map(|value| value.duration_text.clone())
                    .unwrap_or_else(|| if state.probed { "—".into() } else { "…".into() })
                    .into(),
                resolution: meta
                    .map(|value| value.resolution.clone())
                    .unwrap_or_else(|| if state.probed { "—".into() } else { "…".into() })
                    .into(),
                fps: meta
                    .map(|value| value.fps_text.clone())
                    .unwrap_or_else(|| if state.probed { "—".into() } else { "…".into() })
                    .into(),
                codec: meta
                    .map(|value| value.codec_text.clone())
                    .unwrap_or_else(|| if state.probed { "读取失败".into() } else { "…".into() })
                    .into(),
                subtitle: meta
                    .map(|value| value.subtitle_text.clone())
                    .unwrap_or_else(|| if state.probed { "—".into() } else { "…".into() })
                    .into(),
                status: status.into(),
                status_kind,
                busy,
                queued,
                speed: "".into(),
                progress: state.progress.clamp(0, 100),
                selected: selected.contains(path),
            }
        })
        .collect();
    let count = rows.len();
    let selected_count = rows.iter().filter(|row| row.selected).count();
    let busy_selected = rows.iter().any(|row| row.selected && row.busy);
    ui.set_tool_video_items(ModelRc::new(VecModel::from(rows)));
    ui.set_vc_selected_count(selected_count as i32);
    ui.set_vc_busy_selected(busy_selected);
    ui.set_vc_all_selected(count > 0 && selected_count == count);
    ui.set_tool_video_summary(format!("共 {count} 个视频 · 已选 {selected_count}").into());
}

/// ⑧ 行体左击：普通单选 / Ctrl 切换 / Shift 从锚点连选。
fn video_select_click(ui: &AppWindow, index: i32, ctrl: bool, shift: bool) {
    let (len, path, range) = {
        let items = video_items().lock().unwrap();
        if items.is_empty() {
            return;
        }
        let current = index.max(0) as usize;
        if current >= items.len() {
            return;
        }
        let anchor = VIDEO_SELECT_ANCHOR.load(Ordering::SeqCst);
        let anchor = if anchor >= 0 && (anchor as usize) < items.len() {
            anchor as usize
        } else {
            current
        };
        let range = if shift {
            let (low, high) = if anchor <= current {
                (anchor, current)
            } else {
                (current, anchor)
            };
            items[low..=high].to_vec()
        } else {
            Vec::new()
        };
        (items.len(), items[current].clone(), range)
    };
    let _ = len;
    let mut picked = video_selected().lock().unwrap();
    if shift {
        for item in range {
            picked.insert(item);
        }
    } else if ctrl {
        if !picked.remove(&path) {
            picked.insert(path);
        }
        VIDEO_SELECT_ANCHOR.store(index.max(0), Ordering::SeqCst);
    } else {
        picked.clear();
        picked.insert(path);
        VIDEO_SELECT_ANCHOR.store(index.max(0), Ordering::SeqCst);
    }
    drop(picked);
    refresh_video_list(ui);
}

/// ⑧ 框选：按 40px 行高把纵向位移换算成连续行范围。
fn video_select_range(ui: &AppWindow, start: i32, delta_y: f32, ctrl: bool, shift: bool) {
    let (range, range_start) = {
        let items = video_items().lock().unwrap();
        if items.is_empty() {
            return;
        }
        let start = start.max(0) as usize;
        if start >= items.len() {
            return;
        }
        let step = (delta_y / 40.0).round() as isize;
        let end = (start as isize + step).clamp(0, items.len() as isize - 1) as usize;
        let (low, high) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        let (low, high) = if shift {
            let anchor = VIDEO_SELECT_ANCHOR.load(Ordering::SeqCst);
            let anchor = if anchor >= 0 && (anchor as usize) < items.len() {
                anchor as usize
            } else {
                start
            };
            if anchor <= end {
                (anchor, end)
            } else {
                (end, anchor)
            }
        } else {
            (low, high)
        };
        (items[low..=high].to_vec(), start)
    };
    let mut picked = video_selected().lock().unwrap();
    if !shift && !ctrl {
        picked.clear();
    }
    for item in range {
        picked.insert(item);
    }
    VIDEO_SELECT_ANCHOR.store(range_start as i32, Ordering::SeqCst);
    drop(picked);
    refresh_video_list(ui);
}

/// 后台读取视频信息（4 线程）；列表顶部显示「正在读取视频信息… x/N」。
fn spawn_video_meta_probe(weak: &slint::Weak<AppWindow>, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        if let Some(ui) = weak.upgrade() {
            ui.set_tool_video_loading(false);
            ui.set_tool_video_loading_text("".into());
        }
        return;
    }
    // 已经读过信息的路径不再重复探测。
    let targets: Vec<PathBuf> = {
        let states = video_states().lock().unwrap();
        paths
            .into_iter()
            .filter(|path| !states.get(path).map(|state| state.probed).unwrap_or(false))
            .collect()
    };
    let total = targets.len();
    if total == 0 {
        if let Some(ui) = weak.upgrade() {
            ui.set_tool_video_loading(false);
            ui.set_tool_video_loading_text("".into());
        }
        return;
    }
    let initial = weak.clone();
    let text = format!("正在读取视频信息… 0/{total}");
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = initial.upgrade() {
            ui.set_tool_video_loading(true);
            ui.set_tool_video_loading_text(text.into());
        }
    });

    let weak = weak.clone();
    std::thread::spawn(move || {
        let Some((_, Some(probe))) = ffmpeg::locate() else {
            let mut states = video_states().lock().unwrap();
            for path in &targets {
                let state = states.entry(path.clone()).or_default();
                state.probed = true;
                state.status = "无法读取信息".into();
            }
            drop(states);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    refresh_video_list(&ui);
                    ui.set_tool_video_loading(false);
                    ui.set_tool_video_loading_text("".into());
                    ui.set_tool_status("未找到 ffprobe，无法读取视频信息。".into());
                }
            });
            return;
        };
        let weak_cb = weak.clone();
        encode::probe_videos_parallel(&probe, &targets, 4, move |done, path, result| {
            let read_ok = result.is_some();
            {
                let mut states = video_states().lock().unwrap();
                let state = states.entry(path.to_path_buf()).or_default();
                state.probed = true;
                if state.status.is_empty() || state.status == "读取信息…" {
                    state.status = if read_ok {
                        "待压制".to_string()
                    } else {
                        "无法读取信息".to_string()
                    };
                }
                if let Some(probed) = result {
                    state.meta = Some(probed.meta);
                    state.info = Some(probed.info);
                }
            }
            if done == 1 || done % 3 == 0 || done == total {
                let text = format!("正在读取视频信息… {done}/{total}");
                let worker = weak_cb.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = worker.upgrade() {
                        refresh_video_list(&ui);
                        ui.set_tool_video_loading_text(text.into());
                    }
                });
            }
        });
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                refresh_video_list(&ui);
                ui.set_tool_video_loading(false);
                ui.set_tool_video_loading_text("".into());
                if !ui.get_tool_running() {
                    ui.set_tool_status("视频信息读取完成；点“开始压制”执行。".into());
                }
            }
        });
    });
}

/// 合并到列表，跳过已在列表中的路径；返回新增数量。
fn append_video_items(paths: &[PathBuf]) -> usize {
    let mut items = video_items().lock().unwrap();
    // 去重键一次建好，避免每加一个文件都全表 `any`；文件夹展开几万个视频时
    // 原来的 O(n²) 会跑很久。
    let mut existing: HashSet<String> = items
        .iter()
        .map(|path| path.to_string_lossy().to_lowercase())
        .collect();
    let mut added = 0usize;
    let mut states = video_states().lock().unwrap();
    for path in paths {
        if !existing.insert(path.to_string_lossy().to_lowercase()) {
            continue;
        }
        items.push(path.clone());
        if let Some(state) = states.get_mut(path) {
            state.status.clear();
            state.progress = 0;
        }
        added += 1;
    }
    added
}

fn encoder_set_slot() -> &'static Mutex<Option<encode::EncoderSet>> {
    ENCODER_SET.get_or_init(|| Mutex::new(None))
}

/// ⑧ 启动时后台探测编码器，避免第一眼看到空白。
fn start_encoder_detect(weak: &slint::Weak<AppWindow>) {
    let weak = weak.clone();
    std::thread::spawn(move || {
        let Some((ffmpeg, _)) = ffmpeg::locate() else {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_vc_encoder_summary("未找到 ffmpeg，无法探测编码器".into());
                }
            });
            return;
        };
        let set = encode::detect_for_ui(&ffmpeg);
        *encoder_set_slot().lock().unwrap() = Some(set);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_vc_encoder_ready(true);
                // 与 Python 版一致：本机 AV1 没有硬件编码、而 H.265 有硬件时，
                // 自动把编码格式切到 H.265，避免默认掉进慢速 CPU 编码。
                if let Some(set) = encoder_set_slot().lock().unwrap().clone() {
                    let av1_hw = set
                        .av1
                        .as_deref()
                        .map(encode::is_hardware)
                        .unwrap_or(false);
                    let hevc_hw = set
                        .hevc
                        .as_deref()
                        .map(encode::is_hardware)
                        .unwrap_or(false);
                    if ui.get_vc_codec() == 1 && !av1_hw && hevc_hw {
                        ui.set_vc_codec(0);
                        // 只在视频压制页提示，避免其他页面的状态栏挂着无关文案。
                        if ui.get_current_page() == 7 {
                            ui.set_tool_status("AV1 无硬件编码，已自动切到 H.265".into());
                        }
                    }
                }
                refresh_video_param_ui(&ui);
            }
        });
    });
}

/// 根据「模式 + 编码格式 + 编码器」刷新质量 / preset 的建议值与可选项。
fn refresh_video_param_ui(ui: &AppWindow) {
    let Some(set) = encoder_set_slot().lock().unwrap().clone() else {
        ui.set_vc_encoder_summary("正在检测编码器…".into());
        ui.set_vc_preset_hint("正在检测编码器…".into());
        ui.set_vc_passthrough_hint("正在检测编码器…".into());
        ui.set_vc_passthrough_ready(false);
        return;
    };
    ui.set_vc_encoder_summary(set.summary().into());
    let codec = i64::from(ui.get_vc_codec());
    let mode = i64::from(ui.get_vc_mode());
    let encoder = set.for_codec(codec);
    let encoder_ref = encoder.as_deref();
    let passthrough_supported = encoder_ref.is_some_and(|value| value.ends_with("_nvenc"));
    // 640p 要缩放、转封装不重编码，都会离开显存直通链路。
    let passthrough_mode = passthrough_supported && mode != 0 && mode != 3;
    ui.set_vc_passthrough_ready(passthrough_mode);
    if mode == 3 {
        ui.set_vc_passthrough_hint("极速转封装不重新编码，不使用显存直通。".into());
    } else if mode == 0 {
        ui.set_vc_passthrough_hint(
            "640p 模式需要缩放，会走 CPU 滤镜，不使用显存直通。".into(),
        );
    } else if passthrough_supported {
        ui.set_vc_passthrough_hint(
            "支持显存直通：NVENC 且无 CPU 滤镜（旋转 / 缩放 / 硬烧字幕）时，解码帧留在显存；默认并发 1。"
                .into(),
        );
    } else if encoder_ref.is_some() {
        ui.set_vc_passthrough_hint("当前编码器不支持显存直通（仅 NVENC 支持）。".into());
    } else {
        ui.set_vc_passthrough_hint("当前没有可用的视频编码器。".into());
    }
    if !VC_CONCURRENCY_TOUCHED.load(Ordering::SeqCst) {
        ui.set_vc_concurrency(if passthrough_mode { 1 } else { 4 });
    }
    let preset_hint = match encoder_ref {
        Some(value) if value.ends_with("_nvenc") => "数字越小越快，质量越差",
        Some(value) if value.ends_with("_qsv") => "越靠前越快，质量越差",
        Some("libsvtav1" | "libaom-av1" | "librav1e") => "数字越大越快，质量越差",
        Some(_) => "越靠前越快，质量越差",
        None => "按编码器实际参数",
    };
    ui.set_vc_preset_hint(preset_hint.into());
    let codec_key = if codec == 1 { "av1" } else { "hevc" };
    if mode == 3 {
        ui.set_vc_encoder_summary("极速转封装：只换容器，不重新编码".into());
        ui.set_vc_preset_hint("只换容器，preset 不参与编码".into());
        ui.set_vc_preset_options(ModelRc::new(VecModel::from(vec![
            slint::SharedString::from("无"),
        ])));
        ui.set_vc_preset("无".into());
        ui.set_vc_preset_index(0);
        ui.set_vc_quality(0);
        return;
    }
    let quality = match mode {
        1 => 18,
        _ => encode::default_quality(encoder_ref.unwrap_or(""), codec_key) as i32,
    };
    // 高清模式不再追最高画质 preset：按编码器默认来（NVENC HEVC = p4）。
    // 软件 x265 / QSV 的 preset 体系不同，由 default_preset 统一映射。
    let preset = encode::default_preset(encoder_ref, codec);
    let options: Vec<slint::SharedString> = encode::preset_values(encoder_ref)
        .into_iter()
        .map(slint::SharedString::from)
        .collect();
    let index = options
        .iter()
        .position(|value| value.as_str() == preset.as_str())
        .unwrap_or(0) as i32;
    ui.set_vc_quality(quality);
    ui.set_vc_preset_options(ModelRc::new(VecModel::from(options)));
    ui.set_vc_preset(preset.into());
    ui.set_vc_preset_index(index);
}

/// 把一条已保存预设写入界面：按当前编码器重建选项，再覆盖成预设里的质量 / preset。
fn apply_video_preset(ui: &AppWindow, preset: &VideoPreset) {
    refresh_video_param_ui(ui);
    ui.set_vc_quality(preset.quality.clamp(0, 63));
    let options = ui.get_vc_preset_options();
    if let Some(index) = options
        .iter()
        .position(|value| value.as_str() == preset.preset.as_str())
    {
        ui.set_vc_preset(preset.preset.clone().into());
        ui.set_vc_preset_index(index as i32);
        ui.set_tool_status(format!("已应用预设：{}", preset.name).into());
    } else {
        ui.set_tool_status(
            format!(
                "已应用预设「{}」，但 preset「{}」不适用于当前编码器，已保留默认 preset。",
                preset.name, preset.preset
            )
            .into(),
        );
    }
}

#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    fn MessageBeep(u_type: u32) -> i32;
}

fn play_done_sound() {
    #[cfg(windows)]
    unsafe {
        let _ = MessageBeep(0x0000_0040);
    }
}

fn start_video_batch(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_tool_running() || ui.get_tool_video_loading() {
        return;
    }
    if !ui.get_vc_encoder_ready() {
        ui.set_tool_status("正在检测编码器，请稍候…".into());
        return;
    }
    let files: Vec<PathBuf> = {
        let picked = video_selected().lock().unwrap().clone();
        video_items_snapshot()
            .into_iter()
            .filter(|path| picked.contains(path))
            .collect()
    };
    if files.is_empty() {
        show_error("请先勾选要压制的视频（添加文件后默认全选）。");
        return;
    }
    let request = VideoRequest {
        files,
        output: raw_path(&ui.get_tool_output().to_string()),
        mode_index: i64::from(ui.get_vc_mode()),
        codec_index: i64::from(ui.get_vc_codec()),
        quality: i64::from(ui.get_vc_quality()),
        preset: ui.get_vc_preset().to_string(),
        concurrency: i64::from(ui.get_vc_concurrency()).clamp(1, 16) as usize,
        burn_subtitles: ui.get_vc_burn(),
        keep_dv: ui.get_vc_keep_dv(),
        move_success: ui.get_vc_move_success(),
        move_error: ui.get_vc_move_fail(),
        move_grown: ui.get_vc_move_grow(),
        show_console: ui.get_vc_show_console(),
        done_sound: ui.get_vc_done_sound(),
    };
    begin_video_batch(weak, request);
}

fn begin_video_batch(weak: &slint::Weak<AppWindow>, request: VideoRequest) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_tool_running() {
        return;
    }
    vc_stop().store(false, Ordering::SeqCst);
    let count = request.files.len();
    let request_files = request.files.clone();
    {
        let mut states = video_states().lock().unwrap();
        for path in &request.files {
            let state = states.entry(path.clone()).or_default();
            state.status = "排队中".into();
            state.progress = 0;
        }
    }
    refresh_video_list(&ui);
    ui.set_tool_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    ui.set_tool_running(true);
    ui.set_vc_overall_progress(0);
    ui.set_vc_overall_text(format!("0%（0/{count}）").into());
    ui.set_tool_status(format!("正在压制 {count} 个视频…").into());
    // 列表页已经读过的参数直接带进批处理，压制时不再逐文件重跑 ffprobe。
    let cached_infos: HashMap<PathBuf, encode::MediaInfo> = {
        let states = video_states().lock().unwrap();
        request
            .files
            .iter()
            .filter_map(|path| {
                states
                    .get(path)
                    .and_then(|state| state.info.clone())
                    .map(|info| (path.clone(), info))
            })
            .collect()
    };
    let weak = weak.clone();
    std::thread::spawn(move || {
        let logger = weak.clone();
        let mut log = move |message: String, level: u8| {
            push_tool_log(&logger, message, i32::from(level));
        };
        let progress_worker = weak.clone();
        let mut on_progress = move |update: encode::ProgressUpdate| {
            {
                let mut states = video_states().lock().unwrap();
                let state = states.entry(update.path.clone()).or_default();
                state.status = update.status.clone();
                state.progress = i32::from(update.percent);
            }
            let worker = progress_worker.clone();
            let overall = i32::from(update.overall);
            let text = format!("{}%（{}/{}）", update.overall, update.done, update.total);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = worker.upgrade() {
                    refresh_video_list(&ui);
                    ui.set_vc_overall_progress(overall);
                    ui.set_vc_overall_text(text.into());
                }
            });
        };
        let options = encode::Options {
            source: request.files[0].clone(),
            output: request.output.clone().unwrap_or_default(),
            mode: encode::Mode::from_ui(request.mode_index),
            codec_index: request.codec_index,
            quality: request.quality,
            preset: request.preset.clone(),
            concurrency: request.concurrency,
            keep_dv: request.keep_dv,
            move_success: request.move_success,
            move_error: request.move_error,
            move_grown: request.move_grown,
            recursive: true,
            burn_subtitles: request.burn_subtitles,
            show_console: request.show_console,
        };
        let result = encode::run_explicit_with_progress_stop(
            options,
            &request.files,
            &cached_infos,
            &mut log,
            &mut on_progress,
            vc_stop(),
        );
        if request.done_sound && !vc_stop().load(Ordering::SeqCst) {
            play_done_sound();
        }
        let worker = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = worker.upgrade() else { return; };
            ui.set_tool_running(false);
            match result {
                Ok(summary) => {
                    let processed = summary.ok + summary.failed + summary.grown + summary.skipped;
                    if summary.stopped > 0 {
                        let status = format!(
                            "已停止：完成 {} 个（成功 {}，失败 {}，变大 {}，跳过 {}），未处理 {} 个",
                            processed,
                            summary.ok,
                            summary.failed,
                            summary.grown,
                            summary.skipped,
                            summary.stopped
                        );
                        ui.set_tool_status(status.into());
                        // 排队中 / 正在压制的行统一标成已停止；被杀文件的 Final 事件已经写过「已停止」。
                        {
                            let mut states = video_states().lock().unwrap();
                            for path in &request_files {
                                if let Some(state) = states.get_mut(path) {
                                    if state.status == "排队中" || state.status.starts_with("压制中") {
                                        state.status = "已停止".into();
                                        state.progress = 0;
                                    }
                                }
                            }
                        }
                        ui.set_vc_overall_text(
                            format!("已停止（{}/{}）", processed.min(count), count).into(),
                        );
                    } else {
                        let status = format!(
                            "完成：成功 {} 个，失败 {} 个，变大 {} 个，跳过 {} 个",
                            summary.ok, summary.failed, summary.grown, summary.skipped
                        );
                        ui.set_tool_status(status.into());
                        ui.set_vc_overall_progress(100);
                        ui.set_vc_overall_text(format!("100%（{count}/{count}）").into());
                    }
                    // 勾选归档后源文件已搬走，把列表里失效的项清掉。
                    {
                        let mut items = video_items().lock().unwrap();
                        items.retain(|path| path.exists());
                    }
                    {
                        let mut selected = video_selected().lock().unwrap();
                        selected.retain(|path| path.exists());
                    }
                    refresh_video_list(&ui);
                }
                Err(error) => {
                    ui.set_tool_status(format!("压制失败：{error}").into());
                    show_error(&error);
                }
            }
        });
    });
}

fn edit_plan_slot() -> &'static Mutex<Option<rename_tools::Plan>> {
    EDIT_PLAN.get_or_init(|| Mutex::new(None))
}

fn empty_rows() -> ModelRc<RenameRow> {
    ModelRc::new(VecModel::from(Vec::<RenameRow>::new()))
}

fn empty_logs() -> ModelRc<LogLine> {
    ModelRc::new(VecModel::from(Vec::<LogLine>::new()))
}

/// 当前页面的日志（供“复制 / 清空”统一使用）。
fn logs_for_page(ui: &AppWindow, page: i32) -> Vec<LogLine> {
    match page {
        0 => ui.get_group_logs().iter().collect(),
        1 => ui.get_rename_logs().iter().collect(),
        2 => ui.get_flatten_logs().iter().collect(),
        3 => ui.get_empty_logs().iter().collect(),
        6 => ui.get_edit_logs().iter().collect(),
        8 => ui.get_vm_logs().iter().collect(),
        _ => ui.get_tool_logs().iter().collect(),
    }
}

fn clear_logs_for_page(ui: &AppWindow, page: i32) {
    match page {
        0 => ui.set_group_logs(empty_logs()),
        1 => ui.set_rename_logs(empty_logs()),
        2 => ui.set_flatten_logs(empty_logs()),
        3 => ui.set_empty_logs(empty_logs()),
        6 => ui.set_edit_logs(empty_logs()),
        8 => ui.set_vm_logs(empty_logs()),
        _ => ui.set_tool_logs(empty_logs()),
    }
}

fn push_item_log(
    weak: &slint::Weak<AppWindow>,
    message: impl Into<slint::SharedString>,
    level: i32,
) {
    let weak = weak.clone();
    let time = chrono::Local::now().format("%H:%M:%S").to_string();
    let message = message.into();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut lines: Vec<LogLine> = ui.get_edit_logs().iter().collect();
        lines.push(make_log_line(time.into(), message, level));
        if lines.len() > 2000 {
            lines.drain(0..lines.len() - 2000);
        }
        ui.set_edit_logs(ModelRc::new(VecModel::from(lines)));
    });
}

/// 粗略估算一行文本的像素宽度：ASCII 约 7.5px，中文约 14.5px。
/// 用于把列表横向宽度撑到内容长度，避免长路径被裁切。
fn rename_text_width(text: &str) -> f32 {
    text.chars()
        .map(|ch| if ch.is_ascii() { 7.6 } else { 14.5 })
        .sum()
}

fn rename_rows_width(rows: &[RenameRow], use_new: bool) -> f32 {
    let widest = rows
        .iter()
        .map(|row| {
            rename_text_width(if use_new {
                row.new.as_str()
            } else {
                row.old.as_str()
            })
        })
        .fold(0.0f32, f32::max);
    (widest + 28.0).clamp(400.0, 6000.0)
}

fn edit_job(
    ui: &AppWindow,
) -> Option<(SeqMode, usize, i64, TrimMode, TrimOptions)> {
    if ui.get_edit_mode() == 0 {
        let seq_mode = if ui.get_edit_seq_mode() == 1 {
            SeqMode::Prefix
        } else {
            SeqMode::All
        };
        let width = ui.get_edit_seq_width().clamp(1, 10) as usize;
        let start = ui.get_edit_seq_start().max(1) as i64;
        return Some((seq_mode, width, start, TrimMode::Delete, TrimOptions::default()));
    }
    let trim_mode = match ui.get_edit_mode() {
        1 => TrimMode::Add,
        2 => TrimMode::Replace,
        _ => TrimMode::Delete,
    };
    let text = if trim_mode == TrimMode::Add {
        ui.get_edit_add_text().to_string()
    } else {
        ui.get_edit_find_text().to_string()
    };
    if matches!(trim_mode, TrimMode::Add | TrimMode::Replace) && text.trim().is_empty() {
        set_item_status(
            ui,
            if trim_mode == TrimMode::Add {
                "请填写要添加的文字。"
            } else {
                "请填写要查找的文字。"
            },
        );
        return None;
    }
    let options = TrimOptions {
        start: if trim_mode == TrimMode::Add {
            ui.get_edit_add_pos().max(1) as i64
        } else {
            ui.get_edit_start().max(1) as i64
        },
        count: ui.get_edit_count().max(0) as usize,
        from_end: if trim_mode == TrimMode::Add {
            ui.get_edit_add_from_end()
        } else {
            ui.get_edit_from_end()
        },
        include_ext: ui.get_edit_include_ext(),
        add_at_end: false,
        text,
        replacement: ui.get_edit_repl_text().to_string(),
    };
    Some((SeqMode::All, 0usize, 0i64, trim_mode, options))
}

fn item_rows(plan: &rename_tools::Plan, limit: usize) -> Vec<RenameRow> {
    plan.changes
        .iter()
        .take(limit)
        .map(|change| RenameRow {
            old: change.old.to_string_lossy().to_string().into(),
            new: change
                .new
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default()
                .into(),
        })
        .collect()
}

fn set_item_status(ui: &AppWindow, text: impl Into<slint::SharedString>) {
    ui.set_edit_status(text.into());
}

/// 把待处理项同步到页面列表（完整路径，宽度按内容撑开以支持横向滚动）。
fn refresh_item_list(ui: &AppWindow, items: &[PathBuf]) {
    let rows: Vec<RenameRow> = items
        .iter()
        .map(|path| RenameRow {
            old: path.to_string_lossy().to_string().into(),
            new: "".into(),
        })
        .collect();
    let width = rename_rows_width(&rows, false);
    ui.set_edit_items(ModelRc::new(VecModel::from(rows)));
    ui.set_edit_items_width(width);
}

/// 添加路径到列表（去重 + 自然排序），并作废旧预览。
fn filter_item_paths(paths: Vec<PathBuf>, dirs_only: bool) -> (Vec<PathBuf>, usize) {
    if !dirs_only {
        return (paths, 0);
    }
    let mut kept = Vec::with_capacity(paths.len());
    let mut ignored = 0usize;
    for path in paths {
        if path.is_dir() {
            kept.push(path);
        } else {
            ignored += 1;
        }
    }
    (kept, ignored)
}

/// 读取 / 展开列表的原因，用于扫描结束后给出对应提示。
#[derive(Clone)]
enum ScanCause {
    Add {
        added: usize,
        ignored: usize,
        new_paths: Vec<PathBuf>,
    },
    DirsMode,
    Recursive,
}

/// 扫描结束（或命中缓存直接切换）后更新状态栏与日志。
fn finish_edit_scan_notes(
    weak: &slint::Weak<AppWindow>,
    ui: &AppWindow,
    dirs_only: bool,
    recursive: bool,
    total: usize,
    cause: &ScanCause,
) {
    match cause {
        ScanCause::Add { added, ignored, .. } => {
            let ignored_note = if *ignored > 0 {
                format!("；已忽略 {ignored} 个文件（仅处理文件夹）")
            } else {
                String::new()
            };
            let mode_note = if dirs_only {
                "（仅文件夹）"
            } else if recursive {
                "（已展开子目录文件）"
            } else {
                ""
            };
            set_item_status(
                ui,
                format!("已添加 {added} 项，展开后共 {total} 项{mode_note}{ignored_note}；点击“预览”生成改名清单。"),
            );
            push_item_log(
                weak,
                format!("添加 {added} 项，展开后 {total} 项{mode_note}{ignored_note}"),
                0,
            );
        }
        ScanCause::DirsMode => {
            set_item_status(
                ui,
                if dirs_only {
                    "已切换为“仅处理文件夹”：拖入的文件会被忽略，只处理文件夹本身及其直接子文件夹。"
                } else {
                    "已切换为“处理全部项目”：文件与文件夹都参与。"
                },
            );
        }
        ScanCause::Recursive => {
            set_item_status(
                ui,
                if recursive {
                    format!("已展开子目录文件，共 {total} 项；点“预览”生成改名清单。")
                } else {
                    format!("仅取文件夹直接层，共 {total} 项；点“预览”生成改名清单。")
                },
            );
            push_item_log(
                weak,
                format!(
                    "列表已更新：仅文件夹={}；递归子目录={}；共 {total} 项",
                    if dirs_only { "是" } else { "否" },
                    if recursive { "是" } else { "否" }
                ),
                0,
            );
        }
    }
    push_item_log(weak, format!("扫描完成：当前待处理共 {total} 项。"), 0);
}

/// 读取 / 展开待处理列表。
///
/// - `ScanCause::Add`：只展开新增的源路径，与现有列表合并去重后写回（不重扫旧源）；
/// - 模式切换：当前 `(dirs_only, recursive)` 的缓存命中时直接切换列表，未命中再后台
///   按完整 `EDIT_SOURCE` 展开并写入缓存。
fn begin_edit_scan(
    weak: &slint::Weak<AppWindow>,
    dirs_only: bool,
    recursive: bool,
    cause: ScanCause,
) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_edit_loading() {
        return;
    }
    let key = edit_scan_key(dirs_only, recursive);
    let is_add = matches!(&cause, ScanCause::Add { .. });

    // 切换模式：同一批源路径已展开过就直接复用，不再读盘。
    if !is_add {
        let cached = edit_scan_cache().lock().unwrap().get(&key).cloned();
        if let Some(items) = cached {
            *edit_plan_slot().lock().unwrap() = None;
            ui.set_edit_rows(empty_rows());
            ui.set_edit_old_width(0.0);
            ui.set_edit_new_width(0.0);
            *edit_items().lock().unwrap() = items.clone();
            refresh_item_list(&ui, &items);
            ui.set_edit_total(items.len() as i32);
            finish_edit_scan_notes(weak, &ui, dirs_only, recursive, items.len(), &cause);
            return;
        }
    }

    let paths: Vec<PathBuf> = match &cause {
        ScanCause::Add { new_paths, .. } => new_paths.clone(),
        _ => edit_source().lock().unwrap().clone(),
    };

    ui.set_edit_loading(true);
    ui.set_edit_loading_text(
        if dirs_only {
            "正在读取… 已发现 0 个文件夹（已检查 0 项）"
        } else {
            "正在读取… 已扫描 0 项"
        }
        .into(),
    );
    set_item_status(&ui, "正在读取文件，请稍候…");
    *edit_plan_slot().lock().unwrap() = None;
    ui.set_edit_rows(empty_rows());
    ui.set_edit_old_width(0.0);
    ui.set_edit_new_width(0.0);

    push_item_log(
        weak,
        format!(
            "{}：源路径 {} 个；仅文件夹={}；递归子目录={}",
            if is_add { "开始添加" } else { "开始扫描" },
            paths.len(),
            if dirs_only { "是" } else { "否" },
            if recursive { "是" } else { "否" }
        ),
        0,
    );
    for path in paths.iter().take(10) {
        push_item_log(weak, format!("源路径：{}", path.display()), 0);
    }
    if paths.len() > 10 {
        push_item_log(weak, format!("……其余 {} 个源路径未展开。", paths.len() - 10), 0);
    }

    let thread_weak = weak.clone();
    std::thread::spawn(move || {
        let mut last = std::time::Instant::now();
        let progress_weak = thread_weak.clone();
        let expanded = rename_tools::expand_items_with_progress(
            &paths,
            dirs_only,
            recursive,
            &mut |checked, found| {
                if last.elapsed().as_millis() >= 120 {
                    last = std::time::Instant::now();
                    let ui_weak = progress_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            let text = if dirs_only {
                                format!(
                                    "正在读取… 已发现 {found} 个文件夹（已检查 {checked} 项）"
                                )
                            } else {
                                format!("正在读取… 已扫描 {checked} 项")
                            };
                            ui.set_edit_loading_text(text.into());
                        }
                    });
                }
            },
        );
        // 增量添加只合并到现有列表；模式切换整体替换。
        let items = if is_add {
            let existing = edit_items().lock().unwrap().clone();
            rename_tools::merge_sorted(existing, expanded)
        } else {
            expanded
        };
        let total = items.len();
        {
            let mut cache = edit_scan_cache().lock().unwrap();
            if is_add {
                // 源集合变了，其他模式的缓存不再完整；切过去时按需重扫。
                cache.clear();
            }
            cache.insert(key, items.clone());
        }
        *edit_items().lock().unwrap() = items.clone();
        let done_weak = thread_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = done_weak.upgrade() else { return; };
            refresh_item_list(&ui, &items);
            ui.set_edit_total(total as i32);
            ui.set_edit_loading(false);
            ui.set_edit_loading_text("正在读取…".into());
            finish_edit_scan_notes(&done_weak, &ui, dirs_only, recursive, total, &cause);
            // 读取期间又拖进来的项目：接着添加。
            let deferred = std::mem::take(&mut *edit_deferred_add().lock().unwrap());
            if !deferred.is_empty() {
                add_item_paths(&done_weak, deferred);
            }
        });
    });
}

/// 资源管理器多选拖入：winit 为每个文件单独发事件，先攒一小段时间再一次性添加。
fn queue_dropped_item(weak: &slint::Weak<AppWindow>, path: PathBuf) {
    edit_drop_pending().lock().unwrap().push(path);
    let epoch = EDIT_DROP_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let weak = weak.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        if EDIT_DROP_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != epoch {
            return;
        }
        let paths = std::mem::take(&mut *edit_drop_pending().lock().unwrap());
        if paths.is_empty() {
            return;
        }
        let _ = slint::invoke_from_event_loop(move || add_item_paths(&weak, paths));
    });
}

/// ⑧：资源管理器多选拖入同样逐个文件发事件，先攒 200ms 再一次性添加。
fn queue_dropped_video(weak: &slint::Weak<AppWindow>, path: PathBuf) {
    video_drop_pending().lock().unwrap().push(path);
    let epoch = VIDEO_DROP_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let weak = weak.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        if VIDEO_DROP_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != epoch {
            return;
        }
        let paths = std::mem::take(&mut *video_drop_pending().lock().unwrap());
        if paths.is_empty() {
            return;
        }
        let _ = slint::invoke_from_event_loop(move || add_video_paths(&weak, paths));
    });
}

/// ⑨：资源管理器多选拖入同样逐个文件发事件，先攒 200ms 再一次性添加。
fn queue_dropped_merge(weak: &slint::Weak<AppWindow>, path: PathBuf) {
    merge_drop_pending().lock().unwrap().push(path);
    let epoch = MERGE_DROP_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let weak = weak.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        if MERGE_DROP_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != epoch {
            return;
        }
        let paths = std::mem::take(&mut *merge_drop_pending().lock().unwrap());
        if paths.is_empty() {
            return;
        }
        let _ = slint::invoke_from_event_loop(move || vm_add_paths(&weak, paths));
    });
}

/// ⑬：资源管理器多选拖入是逐文件事件，先攒 200ms 再一次性添加。
/// 整批只起一个攒批线程；否则几百个文件就会瞬间创建几百个 sleep 线程。
fn queue_dropped_image(weak: &slint::Weak<AppWindow>, path: PathBuf) {
    image_drop_pending().lock().unwrap().push(path);
    if IMAGE_DROP_TIMER_ACTIVE.swap(true, Ordering::SeqCst) {
        return;
    }
    let weak = weak.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        // 先放开“攒批中”，保证这段时间新到的文件要么被本次 take 走，
        // 要么能自己再起下一批，不会丢。
        IMAGE_DROP_TIMER_ACTIVE.store(false, Ordering::SeqCst);
        let paths = std::mem::take(&mut *image_drop_pending().lock().unwrap());
        if paths.is_empty() {
            return;
        }
        let _ = slint::invoke_from_event_loop(move || add_image_paths(&weak, paths));
    });
}

/// 拖到目录输入框上的文件夹：填入该框，不加入待处理列表。
fn apply_path_field_drop(ui: &AppWindow, field: i32, path: &Path) -> bool {
    let page = ui.get_current_page();
    let text = path.to_string_lossy().to_string();
    match page {
        0 => ui.set_group_source(text.into()),
        1 => ui.set_rename_source(text.into()),
        2 => ui.set_flatten_source(text.into()),
        3 => ui.set_empty_source(text.into()),
        13 => {
            if field == 1 {
                ui.set_image_output_dir(text.into());
            } else if field == 2 {
                ui.set_image_fail_dir(text.into());
            } else {
                return false;
            }
        }
        7 => ui.set_tool_output(text.into()),
        8 => {
            if field == 1 {
                ui.set_vm_move_dir(text.into());
            } else {
                ui.set_vm_output(text.into());
            }
        }
        19 => match field {
            0 if path.is_file() => ui.set_rs_backup_source(text.into()),
            1 if path.is_dir() => ui.set_rs_backup_output(text.into()),
            2 if path.is_file() => ui.set_rs_restore_source(text.into()),
            3 if path.is_dir() => ui.set_rs_restore_output(text.into()),
            _ => return false,
        },
        20 => match field {
            0 if path.is_dir() => {
                ui.set_tool_source(text.into());
                hash_source_changed(ui);
            }
            1 if path.is_file() => {
                ui.set_tool_output(text.into());
                refresh_hash_info(&ui);
            }
            _ => return false,
        },
        22 if path.is_dir() => ui.set_change_root(text.into()),
        p if p > 3 && p != 5 && p != 6 && p != 7 && p != 8 => {
            if field == 1 {
                ui.set_tool_output(text.into());
            } else {
                ui.set_tool_source(text.into());
            }
        }
        _ => return false,
    }
    if page == 19 {
        refresh_resobackup_info(ui);
    }
    true
}

/// ⑧：把拖入/选择的路径并入待处理视频列表；文件夹在后台展开并显示读取进度。
fn add_video_paths(weak: &slint::Weak<AppWindow>, paths: Vec<PathBuf>) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    if ui.get_tool_running() {
        return;
    }
    if ui.get_tool_video_loading() {
        ui.set_tool_status("正在读取上一批视频，请稍候再添加。".into());
        return;
    }

    let mut files: Vec<PathBuf> = Vec::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut ignored = 0usize;
    for path in paths {
        if path.is_file() {
            if encode::is_video_file(&path) {
                files.push(path);
            } else {
                ignored += 1;
            }
        } else if path.is_dir() {
            dirs.push(path);
        } else {
            ignored += 1;
        }
    }

    let added_files = append_video_items(&files);
    {
        // 与 Python 版一致：新加入的视频默认勾选，点“开始压制”即可直接跑。
        let mut picked = video_selected().lock().unwrap();
        for path in &files {
            picked.insert(path.clone());
        }
    }
    refresh_video_list(&ui);
    spawn_video_meta_probe(weak, files.clone());
    if dirs.is_empty() {
        let ignored_note = if ignored > 0 {
            format!("，忽略 {ignored} 个非视频/无效项")
        } else {
            String::new()
        };
        ui.set_tool_status(
            format!("已添加 {added_files} 个视频{ignored_note}；正在读取视频信息…").into(),
        );
        return;
    }

    let recursive = if ui.get_current_page() == 7 {
        true // ⑧ 与 Python 版一致：拖入文件夹时递归展开子目录
    } else {
        ui.get_tool_check3()
    };
    ui.set_tool_video_loading(true);
    ui.set_tool_video_loading_text("正在读取文件夹… 已扫描 0 项".into());
    ui.set_tool_status("正在读取文件夹中的视频…".into());

    let worker = weak.clone();
    std::thread::spawn(move || {
        let mut found: Vec<PathBuf> = Vec::new();
        let mut scanned = 0usize;
        let mut last = std::time::Instant::now();
        for dir in &dirs {
            let mut current = 0usize;
            let progress_worker = worker.clone();
            let result = encode::collect_videos_with_progress(dir, recursive, |count| {
                current = count;
                if last.elapsed() >= std::time::Duration::from_millis(120) {
                    last = std::time::Instant::now();
                    let text = format!("正在读取文件夹… 已扫描 {} 项", scanned + current);
                    let ui_worker = progress_worker.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_worker.upgrade() {
                            ui.set_tool_video_loading_text(text.into());
                        }
                    });
                }
            });
            scanned += current;
            if let Ok(mut videos) = result {
                found.append(&mut videos);
            }
        }

        let found_count = found.len();
        let added = append_video_items(&found);
        {
            let mut picked = video_selected().lock().unwrap();
            for path in &found {
                picked.insert(path.clone());
            }
        }
        let probing = !found.is_empty();
        spawn_video_meta_probe(&worker, found.clone());
        let ignored_note = if ignored > 0 {
            format!("，忽略 {ignored} 个非视频/无效项")
        } else {
            String::new()
        };
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker.upgrade() {
                refresh_video_list(&ui);
                if !probing {
                    ui.set_tool_video_loading(false);
                    ui.set_tool_video_loading_text("".into());
                }
                ui.set_tool_status(
                    format!(
                        "文件夹中读取到 {found_count} 个视频，新增 {added} 个{ignored_note}{}",
                        if probing {
                            "；正在读取视频信息…"
                        } else {
                            "；点“开始压制”执行。"
                        }
                    )
                    .into(),
                );
            }
        });
    });
}

fn add_item_paths(weak: &slint::Weak<AppWindow>, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_edit_loading() {
        let mut queued = edit_deferred_add().lock().unwrap();
        queued.extend(paths);
        let count = queued.len();
        drop(queued);
        set_item_status(
            &ui,
            format!("正在读取上一批文件；已排队 {count} 项，读完自动添加。"),
        );
        return;
    }
    let (dirs_only, recursive) = (ui.get_edit_dirs_only(), ui.get_edit_recursive());
    let (paths, ignored_files) = filter_item_paths(paths, dirs_only);
    let mut added = 0usize;
    let mut new_paths: Vec<PathBuf> = Vec::new();
    {
        let mut source = edit_source().lock().unwrap();
        for path in paths {
            if !source.contains(&path) {
                source.push(path.clone());
                new_paths.push(path);
                added += 1;
            }
        }
        source.sort_by(|a, b| fsops::natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    }
    if added == 0 {
        // 没有新增源路径：不读盘，只给提示。
        let status = if ignored_files > 0 {
            format!("已忽略 {ignored_files} 个文件（仅处理文件夹）；没有新增项目。")
        } else {
            "这些项目已经在列表里。".to_string()
        };
        set_item_status(&ui, &status);
        push_item_log(weak, status, 0);
        return;
    }
    drop(ui);
    begin_edit_scan(
        weak,
        dirs_only,
        recursive,
        ScanCause::Add {
            added,
            ignored: ignored_files,
            new_paths,
        },
    );
}

fn clear_item_paths(weak: &slint::Weak<AppWindow>) {
    if weak
        .upgrade()
        .map(|ui| ui.get_edit_loading())
        .unwrap_or(false)
    {
        return;
    }
    edit_items().lock().unwrap().clear();
    edit_source().lock().unwrap().clear();
    edit_scan_cache().lock().unwrap().clear();
    *edit_plan_slot().lock().unwrap() = None;
    let Some(ui) = weak.upgrade() else { return; };
    ui.set_edit_total(0);
    ui.set_edit_rows(empty_rows());
    ui.set_edit_items(empty_rows());
    ui.set_edit_items_width(0.0);
    ui.set_edit_old_width(0.0);
    ui.set_edit_new_width(0.0);
    ui.set_edit_logs(empty_logs());
    set_item_status(&ui, "已清空列表，重新添加文件或文件夹。");
}

fn item_dirs_mode(weak: &slint::Weak<AppWindow>, dirs_only: bool) {
    let Some(ui) = weak.upgrade() else { return; };
    ui.set_edit_dirs_only(dirs_only);
    let recursive = ui.get_edit_recursive();
    drop(ui);
    begin_edit_scan(weak, dirs_only, recursive, ScanCause::DirsMode);
}

fn item_recursive_mode(weak: &slint::Weak<AppWindow>, recursive: bool) {
    let Some(ui) = weak.upgrade() else { return; };
    let dirs_only = ui.get_edit_dirs_only();
    drop(ui);
    begin_edit_scan(weak, dirs_only, recursive, ScanCause::Recursive);
}

fn preview_items(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_edit_running() {
        return;
    }
    let raw = edit_items().lock().unwrap().clone();
    if raw.is_empty() {
        set_item_status(&ui, "请先添加文件或文件夹。");
        return;
    }
    // EDIT_ITEMS 在添加/切换模式时已按 dirs_only / recursive 展开，这里直接作为最终待处理项。
    let seq_mode_ui = ui.get_edit_mode() == 0;
    let Some((seq_mode, width, start, trim_mode, options)) = edit_job(&ui) else {
        return;
    };

    ui.set_edit_running(true);
    set_item_status(&ui, "正在生成预览，请稍候…");

    let preview_note = if seq_mode_ui {
        format!("序号模式={seq_mode:?}，宽度={width}，起始={start}")
    } else {
        let add_pos_note = if trim_mode == TrimMode::Add {
            format!(
                "{}第{}位",
                if options.from_end { "从后" } else { "从前" },
                options.start
            )
        } else if options.add_at_end {
            "名称后".to_string()
        } else {
            "名称前".to_string()
        };
        format!(
            "处理模式={trim_mode:?}，起始位置={}，数量={}，从末尾={}，含后缀={}，添加位置={}，文字={:?}，替换为={:?}",
            options.start,
            options.count,
            if options.from_end { "是" } else { "否" },
            if options.include_ext { "是" } else { "否" },
            add_pos_note,
            options.text,
            options.replacement
        )
    };
    let preview_total = raw.len();
    push_item_log(
        weak,
        format!("开始生成预览：待处理 {preview_total} 项；{preview_note}"),
        0,
    );

    let worker = weak.clone();
    std::thread::spawn(move || {
        let items = raw;
        let plan = if seq_mode_ui {
            rename_tools::plan_seq_items(&items, seq_mode, width, start)
        } else {
            rename_tools::plan_trim_items(&items, trim_mode, &options)
        };
        let rows = item_rows(&plan, 5000);
        let old_width = rename_rows_width(&rows, false);
        let new_width = rename_rows_width(&rows, true);
        let count = plan.changes.len();
        let skipped = plan.skipped.len();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = worker.upgrade() else { return; };
            ui.set_edit_running(false);
            ui.set_edit_old_width(old_width);
            ui.set_edit_new_width(new_width);
            ui.set_edit_rows(ModelRc::new(VecModel::from(rows)));
            push_item_log(
                &worker,
                format!("预览完成：待改名 {count} 个，跳过 {skipped} 个。"),
                0,
            );
            for (path, reason) in plan.skipped.iter().take(20) {
                push_item_log(
                    &worker,
                    format!("跳过：{}；原因：{reason}", path.display()),
                    1,
                );
            }
            if plan.skipped.len() > 20 {
                push_item_log(
                    &worker,
                    format!("……其余 {} 个跳过项未展开。", plan.skipped.len() - 20),
                    1,
                );
            }
            for change in plan.changes.iter().take(20) {
                push_item_log(
                    &worker,
                    format!(
                        "改名预览：{} -> {}",
                        change.old.display(),
                        change.new.display()
                    ),
                    0,
                );
            }
            if plan.changes.len() > 20 {
                push_item_log(
                    &worker,
                    format!("……其余 {} 条改名预览未展开。", plan.changes.len() - 20),
                    0,
                );
            }
            *edit_plan_slot().lock().unwrap() = Some(plan);
            set_item_status(
                &ui,
                format!("预览完成：待改名 {count} 个，跳过 {skipped} 个；确认后执行。"),
            );
        });
    });
}

fn request_item_execute(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return; };
    let stats = edit_plan_slot()
        .lock()
        .unwrap()
        .as_ref()
        .map(|plan| (plan.changes.len(), plan.skipped.len()));
    let Some((count, skipped)) = stats else {
        set_item_status(&ui, "请先预览，确认清单后再执行。");
        return;
    };
    if count == 0 {
        set_item_status(&ui, "没有需要处理的项。");
        return;
    }
    let message = format!(
        "待改名 {count} 个，跳过 {skipped} 个。\n\n操作不可自动恢复，建议先备份。"
    );
    *pending_slot().lock().unwrap() = Some(PendingAction::ItemPlan);
    post_dialog(DialogKind::Confirm, "确认执行重命名", &message, true, "确认执行");
}

fn run_item_plan(weak: &slint::Weak<AppWindow>) {
    let plan = edit_plan_slot().lock().unwrap().take();
    let Some(plan) = plan else {
        if let Some(ui) = weak.upgrade() {
            set_item_status(&ui, "请先预览，确认清单后再执行。");
        }
        return;
    };
    if plan.changes.is_empty() {
        if let Some(ui) = weak.upgrade() {
            set_item_status(&ui, "没有需要处理的项。");
        }
        return;
    }
    let Some(ui) = weak.upgrade() else { return; };
    ui.set_edit_running(true);
    set_item_status(&ui, "正在执行重命名，请稍候…");
    drop(ui);

    let worker = weak.clone();
    std::thread::spawn(move || {
        let logger = worker.clone();
        let started = std::time::Instant::now();
        push_item_log(
            &logger,
            format!(
                "开始执行两阶段改名：{} 项；预览阶段跳过 {} 项",
                plan.changes.len(),
                plan.skipped.len()
            ),
            0,
        );
        for (path, reason) in plan.skipped.iter().take(20) {
            push_item_log(
                &logger,
                format!("执行前跳过：{}；原因：{reason}", path.display()),
                1,
            );
        }
        let mut log = move |message: String| push_item_log(&logger, message, 0);
        let result = fsops::apply_two_phase(&plan.changes, &mut log);
        let status = format!(
            "完成：成功 {} 个，失败 {} 个，跳过 {} 个，耗时 {:.2} 秒",
            result.success,
            result.failed,
            result.skipped,
            started.elapsed().as_secs_f64()
        );
        push_item_log(&worker, status.clone(), 0);
        edit_items().lock().unwrap().clear();
        edit_source().lock().unwrap().clear();
        edit_scan_cache().lock().unwrap().clear();
        let worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker.upgrade() {
                ui.set_edit_running(false);
                ui.set_edit_rows(empty_rows());
                ui.set_edit_total(0);
                ui.set_edit_items(empty_rows());
                ui.set_edit_items_width(0.0);
                ui.set_edit_old_width(0.0);
                ui.set_edit_new_width(0.0);
                set_item_status(&ui, status.clone());
                show_info("执行完成", &status);
            }
        });
    });
}

fn read_image_options(ui: &AppWindow) -> ImageOptionsState {
    ImageOptionsState {
        save_mode: ui.get_image_save_mode(),
        output_dir: ui.get_image_output_dir().to_string(),
        enable_compress: ui.get_image_enable_compress(),
        keep_exif: ui.get_image_keep_exif(),
        encoder: ui.get_image_encoder(),
        collect_failed: ui.get_image_collect_failed(),
        fail_dir: ui.get_image_fail_dir().to_string(),
        out_format: ui.get_image_out_format(),
        quality: ui.get_image_quality().round() as i32,
        multithread: ui.get_image_multithread(),
        remember: ui.get_image_remember(),
        force: ui.get_image_force(),
        enable_log: ui.get_image_enable_log(),
    }
}

fn apply_image_options(ui: &AppWindow, options: &ImageOptionsState) {
    ui.set_image_save_mode(options.save_mode);
    ui.set_image_output_dir(options.output_dir.clone().into());
    ui.set_image_enable_compress(options.enable_compress);
    ui.set_image_keep_exif(options.keep_exif);
    ui.set_image_encoder(options.encoder);
    ui.set_image_collect_failed(options.collect_failed);
    ui.set_image_fail_dir(options.fail_dir.clone().into());
    ui.set_image_out_format(options.out_format);
    ui.set_image_quality(options.quality as f32);
    ui.set_image_multithread(options.multithread);
    ui.set_image_remember(options.remember);
    ui.set_image_force(options.force);
    ui.set_image_enable_log(options.enable_log);
}

fn start_image_compress(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return };
    if ui.get_tool_running() {
        return;
    }
    let files = image_items_snapshot();
    if files.is_empty() {
        show_error("请先把图片或文件夹添加到列表，再点「一键压缩」。");
        return;
    }
    let state = image_options().lock().unwrap().clone();
    if state.save_mode == 2 && state.output_dir.trim().is_empty() {
        show_error("保存到指定路径时必须先在「操作选项」里填写输出目录。");
        return;
    }
    let options = image_compress::Options {
        source: files[0].clone(),
        save_mode: i64::from(state.save_mode),
        outdir: PathBuf::from(state.output_dir.trim()),
        to_jpeg: state.out_format == 1,
        quality: state.quality.clamp(1, 100) as u8,
        force: state.force,
        recursive: true,
        enable_compress: state.enable_compress,
        keep_exif: state.keep_exif,
        encoder: i64::from(state.encoder),
        collect_failed: state.collect_failed,
        faildir: PathBuf::from(state.fail_dir.trim()),
        enable_log: state.enable_log,
    };
    // 勾选“多线程”时按逻辑核心数并发，最多 8 路，避免大量 24MP 图片同时解码把内存打满。
    let workers = if state.multithread {
        std::thread::available_parallelism()
            .map(|value| value.get())
            .unwrap_or(4)
            .clamp(1, 8)
    } else {
        1
    };

    ui.set_tool_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    ui.set_tool_running(true);
    ui.set_tool_status("正在压缩图片，请稍候…".into());
    ui.set_image_progress(0);
    ui.set_image_progress_text("0%".into());
    {
        let mut states = image_states().lock().unwrap();
        states.clear();
        for (index, path) in files.iter().enumerate() {
            states.insert(
                path.clone(),
                if index < workers {
                    "压缩中…".into()
                } else {
                    "排队中".into()
                },
            );
        }
    }
    image_results().lock().unwrap().clear();
    refresh_image_list(&ui);

    let worker = weak.clone();
    let log_path = image_compress::compressor_log_file();
    let log_enabled = options.enable_log;
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let mut image_log = ToolLogBatch::new(worker.clone());
        let progress_worker = worker.clone();
        let progress_state = Arc::new(Mutex::new((Instant::now(), -1i32)));
        let progress = move |done: usize, total: usize| {
            let percent = if total == 0 {
                0
            } else {
                ((done as f64 / total as f64) * 100.0).round() as i32
            };
            let should_send = {
                let mut state = progress_state.lock().unwrap();
                let changed = percent != state.1;
                let due = state.0.elapsed() >= Duration::from_millis(200);
                if changed && (due || percent >= 100) {
                    state.0 = Instant::now();
                    state.1 = percent;
                    true
                } else {
                    false
                }
            };
            if !should_send {
                return;
            }
            let text = format!("{done}/{total}（{percent}%）");
            let ui_worker = progress_worker.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_worker.upgrade() {
                    ui.set_image_progress(percent.clamp(0, 100));
                    ui.set_image_progress_text(text.into());
                    refresh_image_list(&ui);
                }
            });
        };
        let file_done = move |item: &image_compress::FileResult| {
            // 状态和结果必须落在同一个键上：覆盖原图并统一 JPG 时输出换了扩展名
            // （如 a.png → a.jpg），key 用新路径。同时立刻把列表里的行原位换到新路径，
            // 否则整批跑完前会出现“状态已是完成、压缩后大小/节省却是 —”的错位。
            let mut key = item.target.clone().unwrap_or_else(|| item.path.clone());
            if key != item.path {
                let mut all = tool_images().lock().unwrap();
                if let Some(slot) = all.iter_mut().find(|path| **path == item.path) {
                    *slot = key.clone();
                } else {
                    // 列表里找不到源路径（例如运行期间被移除）：退回按源路径记账，
                    // 保证同一行上状态和结果始终一致。
                    key = item.path.clone();
                }
            }
            let mut states = image_states().lock().unwrap();
            let mut results = image_results().lock().unwrap();
            if key != item.path {
                states.remove(&item.path);
                results.remove(&item.path);
            }
            states.insert(key.clone(), item.status.into());
            results.insert(
                key,
                ImageResultInfo {
                    quality: item.quality,
                    before: Some(item.before),
                    after: item.after,
                    category: item.category,
                },
            );
        };
        let file_started = move |path: &Path| {
            image_states()
                .lock()
                .unwrap()
                .insert(path.to_path_buf(), "压缩中…".into());
        };
        let result = {
            let mut log = |message: String, level: u8| image_log.push(message, level);
            if workers > 1 {
                image_compress::run_files_report_concurrent(
                    &options,
                    files,
                    workers,
                    &mut log,
                    &progress,
                    &file_started,
                    &file_done,
                )
            } else {
                image_compress::run_files_report_observed(
                    &options,
                    files,
                    &mut log,
                    &progress,
                    &file_done,
                )
            }
        };
        image_log.flush();
        let result_worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = result_worker.upgrade() else { return };
            ui.set_tool_running(false);
            match result {
                Ok(batch) => {
                    {
                        let mut all = tool_images().lock().unwrap();
                        for item in &batch.files {
                            let Some(target) = item.target.as_ref() else { continue };
                            if target == &item.path {
                                continue;
                            }
                            if let Some(slot) = all.iter_mut().find(|path| **path == item.path) {
                                *slot = target.clone();
                            }
                        }
                        all.sort_by(|a, b| fsops::natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
                    }
                    {
                        let mut states = image_states().lock().unwrap();
                        let mut results = image_results().lock().unwrap();
                        for item in &batch.files {
                            let key = item.target.clone().unwrap_or_else(|| item.path.clone());
                            if key != item.path {
                                states.remove(&item.path);
                                results.remove(&item.path);
                            }
                            states.insert(key.clone(), item.status.into());
                            results.insert(
                                key,
                                ImageResultInfo {
                                    quality: item.quality,
                                    before: Some(item.before),
                                    after: item.after,
                                    category: item.category,
                                },
                            );
                        }
                    }
                    refresh_image_list(&ui);
                    ui.set_image_progress(100);
                    ui.set_image_progress_text("完成".into());
                    let summary = &batch.summary;
                    let status = format!(
                        "完成：压缩 {} 个，跳过 {} 个（动图 {}、只读 {}、变大 {}、通过 {}），失败 {} 个",
                        summary.ok,
                        summary.animated + summary.readonly + summary.passed + summary.bigger,
                        summary.animated,
                        summary.readonly,
                        summary.bigger,
                        summary.passed,
                        summary.failed
                    );
                    let log_note = if log_enabled {
                        format!("详细日志：{}", log_path.display())
                    } else {
                        "详细日志未开启：请在“操作选项”勾选“开启详细日志（compressor.log）”。".to_string()
                    };
                    ui.set_tool_status(status.clone().into());
                    push_tool_log(
                        &result_worker,
                        format!(
                            "处理结束：耗时 {:.2} 秒；{status}；{log_note}",
                            started.elapsed().as_secs_f64()
                        ),
                        0,
                    );
                    show_info("完成", &format!("{status}\n{log_note}"));
                }
                Err(error) => {
                    ui.set_tool_status(format!("处理失败：{error}").into());
                    push_tool_log(&result_worker, format!("处理失败：{error}"), 2);
                    show_error(&error);
                }
            }
        });
    });
}

/// 备份面板的“大小 / 单片 / 预计命名”：只读源文件元信息，不扫描内容。
fn refresh_rs_backup_info(ui: &AppWindow) {
    ui.set_rs_backup_source_note("选择文件后显示大小".into());
    ui.set_rs_backup_shard_note("单片按阈值估算".into());
    ui.set_rs_backup_estimate_main("选择文件后计算分片命名".into());
    ui.set_rs_backup_estimate_sub("不会修改或删除源文件".into());

    let Some(source) = raw_path(&ui.get_rs_backup_source()) else {
        return;
    };
    let Ok(metadata) = fs::metadata(&source) else {
        ui.set_rs_backup_source_note("找不到文件".into());
        return;
    };
    if !metadata.is_file() {
        ui.set_rs_backup_source_note("请选择文件，而不是文件夹".into());
        return;
    }

    let size = metadata.len();
    let shares = ui.get_rs_shares().max(0) as usize;
    let threshold = ui.get_rs_threshold().max(1) as usize;
    let encrypt = ui.get_rs_encrypt();
    let hide_name = encrypt && ui.get_rs_encrypt_filename();
    ui.set_rs_backup_source_note(format!("{} · 可读", video_merge::format_size(size)).into());

    let payload = size.saturating_add(if encrypt { 16 } else { 0 });
    let per_shard = payload / threshold as u64
        + if payload % threshold as u64 != 0 { 1 } else { 0 };
    ui.set_rs_backup_shard_note(format!("单片约 {}", video_merge::format_size(per_shard)).into());

    let output = raw_path(&ui.get_rs_backup_output());
    let output_text = output
        .as_ref()
        .map(|path| format!("输出到 {}", path.display()))
        .unwrap_or_else(|| "默认输出到源文件所在目录".to_string());
    ui.set_rs_backup_estimate_sub(format!("{output_text}；不会修改或删除源文件").into());

    if hide_name {
        ui.set_rs_backup_estimate_main("文件名已加密，分片前缀将在备份时生成".into());
        return;
    }

    let file_name = source
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    if file_name.is_empty() {
        return;
    }
    let prefix = rsbackup::split_name(&file_name);
    ui.set_rs_backup_estimate_main(
        format!(
            "将生成 {prefix}.rs.001 … {prefix}.rs.{:03} + {prefix}.rsmeta",
            shares
        )
        .into(),
    );
}

/// 恢复面板的识别结果：选中文件后立即读取元数据，但不解密、不重建。
fn refresh_rs_restore_info(ui: &AppWindow) {
    ui.set_rs_restore_summary("选择 .rsmeta 或 .rs001 后自动识别".into());
    ui.set_rs_restore_detail("支持 .rsmeta / .rs001 · 恢复后校验 SHA-256".into());
    ui.set_rs_restore_state(0);
    ui.set_rs_restore_encrypted(false);
    ui.set_rs_restore_password_enabled(false);
    ui.set_rs_restore_estimate_main("选择分片后显示输出文件".into());
    ui.set_rs_restore_estimate_sub("恢复后校验 SHA-256".into());

    let Some(source) = raw_path(&ui.get_rs_restore_source()) else {
        return;
    };
    if !source.is_file() {
        return;
    }

    let info = match rsbackup::inspect_restore(&source) {
        Ok(info) => info,
        Err(error) => {
            ui.set_rs_restore_summary("无法识别该文件".into());
            ui.set_rs_restore_detail(error.into());
            ui.set_rs_restore_state(3);
            ui.set_rs_restore_password_enabled(true);
            ui.set_rs_restore_estimate_main("请选择有效的 .rsmeta 或 .rs.NNN 分片".into());
            return;
        }
    };

    let hidden_name = info.encrypt_filename;
    let mut summary = Vec::new();
    if !info.original_name.is_empty() {
        summary.push(info.original_name.clone());
    }
    if let Some(size) = info.original_size {
        summary.push(video_merge::format_size(size));
    }
    summary.push(format!("{} 份 / 任意 {} 份", info.total, info.threshold));
    if info.encrypted {
        summary.push("已加密".into());
    } else if info.meta_source == "header" {
        summary.push("加密状态未知".into());
    } else {
        summary.push("未加密".into());
    }
    if hidden_name {
        summary.push("原文件名已隐藏".into());
    }
    ui.set_rs_restore_summary(summary.join(" · ").into());

    let mut detail = match info.meta_source.as_str() {
        "rsmeta" => {
            let label = info
                .meta_path
                .as_ref()
                .and_then(|path| Path::new(path).file_name())
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_else(|| "元数据".to_string());
            format!("来源 {label} · 恢复后校验 SHA-256")
        }
        "embedded" => format!(
            "来自分片内嵌元数据 · 可用 {}/{} 片",
            info.available, info.total
        ),
        _ => "仅凭分片头无法判断原文件名与加密状态".to_string(),
    };
    if hidden_name {
        detail.push_str(" · 密码验证后才能确定原文件名");
    }
    if !info.warning.is_empty() {
        detail.push_str(" · ");
        detail.push_str(&info.warning);
    }
    ui.set_rs_restore_detail(detail.into());

    let state = if info.available < info.threshold {
        3
    } else if info.meta_source == "header" || !info.warning.is_empty() {
        2
    } else {
        1
    };
    ui.set_rs_restore_state(state);
    ui.set_rs_restore_encrypted(info.encrypted);
    ui.set_rs_restore_password_enabled(info.encrypted || info.meta_source == "header");

    let output_dir = raw_path(&ui.get_rs_restore_output())
        .unwrap_or_else(|| PathBuf::from(&info.directory).join("rebuild"));
    if !info.original_name.is_empty() {
        let target = output_dir.join(&info.original_name);
        ui.set_rs_restore_estimate_main(format!("输出 {}", target.display()).into());
    } else if hidden_name {
        ui.set_rs_restore_estimate_main("输出名以密码验证后的解密结果为准".into());
    } else {
        ui.set_rs_restore_estimate_main("输出名未知，恢复后按元数据决定".into());
    }
    ui.set_rs_restore_estimate_sub(
        format!("读取 {} 个分片，合并后校验 SHA-256", info.threshold).into(),
    );
}

fn refresh_resobackup_info(ui: &AppWindow) {
    refresh_rs_backup_info(ui);
    refresh_rs_restore_info(ui);
}

fn reset_resobackup_fields(ui: &AppWindow) {
    if ui.get_rs_mode() == 0 {
        ui.set_rs_backup_source("".into());
        ui.set_rs_backup_output("".into());
        ui.set_rs_shares(8);
        ui.set_rs_threshold(5);
        ui.set_rs_password("".into());
        ui.set_rs_encrypt(false);
        ui.set_rs_encrypt_filename(false);
        ui.set_tool_status("备份参数已重置。".into());
    } else {
        ui.set_rs_restore_source("".into());
        ui.set_rs_restore_output("".into());
        ui.set_rs_restore_password("".into());
        ui.set_tool_status("恢复参数已重置。".into());
    }
    refresh_resobackup_info(ui);
}

fn start_resobackup(weak: &slint::Weak<AppWindow>, request: ResoBackupRequest) {
    let Some(ui) = weak.upgrade() else { return };
    if ui.get_tool_running() {
        return;
    }
    ui.set_tool_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    ui.set_tool_running(true);
    ui.set_tool_status(if request.restore {
        "正在恢复，请稍候…"
    } else {
        "正在备份，请稍候…"
    }.into());

    let worker = weak.clone();
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let logger = worker.clone();
        let mut log = move |message: String, level: u8| {
            push_tool_log(&logger, message, i32::from(level));
        };
        push_tool_log(
            &worker,
            if request.restore {
                format!("开始恢复：{}", request.source.display())
            } else {
                format!(
                    "开始备份：{} → {}（{} 片 / 阈值 {}）",
                    request.source.display(),
                    request
                        .output
                        .as_ref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "源文件目录".to_string()),
                    request.shares,
                    request.threshold
                )
            },
            0,
        );
        let result = if request.restore {
            rsbackup::run_restore(
                &request.source,
                &request.password,
                request.output.as_deref().unwrap_or(Path::new("")),
                &mut log,
            )
            .map(|path| format!("恢复完成：{}", path.display()))
        } else {
            rsbackup::run_backup(
                &rsbackup::BackupOptions {
                    input: request.source.clone(),
                    output: request.output.clone().unwrap_or_default(),
                    shares: request.shares,
                    threshold: request.threshold,
                    password: request.password.clone(),
                    encrypt: request.encrypt,
                    encrypt_filename: request.encrypt_filename,
                },
                &mut log,
            )
            .map(|result| {
                format!(
                    "备份完成：{} 片，元数据 {}",
                    result.shards, result.meta_path
                )
            })
        };
        let elapsed = started.elapsed().as_secs_f64();
        let worker_done = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = worker_done.upgrade() else { return };
            ui.set_tool_running(false);
            match result {
                Ok(message) => {
                    ui.set_tool_status(message.clone().into());
                    push_tool_log(
                        &worker_done,
                        format!("处理结束：耗时 {elapsed:.2} 秒；{message}"),
                        0,
                    );
                    show_info("完成", &format!("{message}\n详情见日志。"));
                }
                Err(error) => {
                    ui.set_tool_status(format!("处理失败：{error}").into());
                    push_tool_log(&worker_done, format!("处理失败：{error}"), 2);
                    show_error(&error);
                }
            }
        });
    });
}

fn begin_tool(weak: &slint::Weak<AppWindow>, request: ToolRequest) {    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_tool_running() {
        return;
    }
    ui.set_tool_source(request.source.to_string_lossy().to_string().into());
    if let Some(path) = &request.output {
        ui.set_tool_output(path.to_string_lossy().to_string().into());
    }
    ui.set_tool_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    ui.set_tool_running(true);
    ui.set_tool_status("正在处理，请稍候…".into());

    let request_summary = format!(
        "页面={} 源={} 输出={} 选择={} 数字={} 复选={}/{}/{}/{}/{} 文本={:?} 文本2={:?} 文件列表={} 项",
        request.page,
        request.source.display(),
        request
            .output
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "（默认）".to_string()),
        request.select,
        request.number,
        request.check1,
        request.check2,
        request.check3,
        request.check4,
        request.check5,
        request.text,
        request.text2,
        request.files.len()
    );
    push_tool_log(&weak.clone(), format!("开始处理：{request_summary}"), 0);

    ui.set_tool_progress(0);
    ui.set_tool_progress_text("0%".into());
    {
        let progress_worker = weak.clone();
        let total_page = request.page;
        tools::set_progress_hook(Some(Box::new(move |done, total| {
            if total_page != 10 {
                return;
            }
            let percent = if total == 0 {
                0
            } else {
                ((done as f64 / total as f64) * 100.0).round() as i32
            };
            let text = format!("{done}/{total}（{percent}%）");
            let worker = progress_worker.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = worker.upgrade() {
                    ui.set_tool_progress(percent.clamp(0, 100));
                    ui.set_tool_progress_text(text.into());
                }
            });
        })));
    }

    let worker = weak.clone();
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let logger = worker.clone();
        let log = move |message: String, level: i32| push_tool_log(&logger, message, level);
        let result = tools::run(
            tools::Params {
                page: request.page,
                source: &request.source,
                output: request.output.as_deref(),
                text: &request.text,
                number: request.number,
                check1: request.check1,
                check2: request.check2,
                check3: request.check3,
                check4: request.check4,
                check5: request.check5,
                select: i64::from(request.select),
                text2: &request.text2,
                files: &request.files,
            },
            &log,
        );
        tools::set_progress_hook(None);
        let succeeded = result.is_ok();
        let status = match &result {
            Ok(message) => message.clone(),
            Err(message) => {
                push_tool_log(&worker, format!("处理失败：{message}"), 2);
                format!("处理失败：{message}")
            }
        };
        push_tool_log(
            &worker,
            format!(
                "处理结束：耗时 {:.2} 秒；结果：{status}",
                started.elapsed().as_secs_f64()
            ),
            if succeeded { 0 } else { 2 },
        );
        let worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker.upgrade() {
                ui.set_tool_status(status.clone().into());
                ui.set_tool_running(false);
                if succeeded {
                    ui.set_tool_progress(100);
                    ui.set_tool_progress_text("完成".into());
                    show_info("完成", &format!("{status}\n详情见日志。"));
                } else {
                    show_error(&status);
                }
            }
        });
    });
}
fn push_log(weak: &slint::Weak<AppWindow>, message: impl Into<slint::SharedString>, level: i32) {
    let weak = weak.clone();
    let time = chrono::Local::now().format("%H:%M:%S").to_string();
    let message = message.into();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let mut lines: Vec<LogLine> = ui.get_group_logs().iter().collect();
            lines.push(make_log_line(time.into(), message, level));
            if lines.len() > 2000 {
                lines.drain(0..lines.len() - 2000);
            }
            ui.set_group_logs(ModelRc::new(VecModel::from(lines)));
        }
    });
}

fn push_flatten_log(
    weak: &slint::Weak<AppWindow>,
    message: impl Into<slint::SharedString>,
    level: i32,
) {
    let weak = weak.clone();
    let time = chrono::Local::now().format("%H:%M:%S").to_string();
    let message = message.into();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let mut lines: Vec<LogLine> = ui.get_flatten_logs().iter().collect();
            lines.push(make_log_line(time.into(), message, level));
            if lines.len() > 2000 {
                lines.drain(0..lines.len() - 2000);
            }
            ui.set_flatten_logs(ModelRc::new(VecModel::from(lines)));
        }
    });
}

fn push_empty_log(
    weak: &slint::Weak<AppWindow>,
    message: impl Into<slint::SharedString>,
    level: i32,
) {
    let weak = weak.clone();
    let time = chrono::Local::now().format("%H:%M:%S").to_string();
    let message = message.into();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let mut lines: Vec<LogLine> = ui.get_empty_logs().iter().collect();
            lines.push(make_log_line(time.into(), message, level));
            if lines.len() > 2000 {
                lines.drain(0..lines.len() - 2000);
            }
            ui.set_empty_logs(ModelRc::new(VecModel::from(lines)));
        }
    });
}

fn push_tool_log(
    weak: &slint::Weak<AppWindow>,
    message: impl Into<slint::SharedString>,
    level: i32,
) {
    let time = chrono::Local::now().format("%H:%M:%S").to_string();
    push_tool_log_batch(
        weak,
        vec![make_log_line(time.into(), message.into(), level)],
    );
}

fn push_tool_log_batch(weak: &slint::Weak<AppWindow>, batch: Vec<LogLine>) {
    if batch.is_empty() {
        return;
    }
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let mut lines: Vec<LogLine> = ui.get_tool_logs().iter().collect();
            lines.extend(batch);
            if lines.len() > 2000 {
                lines.drain(0..lines.len() - 2000);
            }
            ui.set_tool_logs(ModelRc::new(VecModel::from(lines)));
        }
    });
}

/// 图片压缩逐文件日志很多，按 80 条 / 200ms 合并成一次 UI 刷新。
/// 否则每张图都 invoke 一次、每次都重建整份日志模型，事件循环会被堵死。
struct ToolLogBatch {
    weak: slint::Weak<AppWindow>,
    pending: Vec<LogLine>,
    last: Instant,
}

impl ToolLogBatch {
    fn new(weak: slint::Weak<AppWindow>) -> Self {
        Self {
            weak,
            pending: Vec::new(),
            last: Instant::now(),
        }
    }

    fn push(&mut self, message: impl Into<slint::SharedString>, level: u8) {
        let time = chrono::Local::now().format("%H:%M:%S").to_string();
        self.pending
            .push(make_log_line(time.into(), message.into(), i32::from(level)));
        if self.pending.len() >= 80 || self.last.elapsed() >= Duration::from_millis(200) {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let batch = std::mem::take(&mut self.pending);
        self.last = Instant::now();
        push_tool_log_batch(&self.weak, batch);
    }
}

/// 大批量逐个文件写日志时，按 80 条 / 200ms 合并成一次 UI 刷新，
/// 避免几万条日志把事件循环堵死（扫描会看似停在某个百分比）。
struct ScanLog {
    weak: slint::Weak<AppWindow>,
    pending: Vec<LogLine>,
    last: Instant,
}

impl ScanLog {
    fn new(weak: slint::Weak<AppWindow>) -> Self {
        Self {
            weak,
            pending: Vec::new(),
            last: Instant::now(),
        }
    }

    fn push(&mut self, message: impl Into<slint::SharedString>, level: u8) {
        let time = chrono::Local::now().format("%H:%M:%S").to_string();
        let line = make_log_line(time.into(), message.into(), i32::from(level));
        append_hash_session_log(line.clone());
        self.pending.push(line);
        if self.pending.len() >= 80 || self.last.elapsed() >= Duration::from_millis(200) {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let batch = std::mem::take(&mut self.pending);
        self.last = Instant::now();
        push_tool_log_batch(&self.weak, batch);
    }
}

fn path_if_dir_or_parent(raw: &str) -> Option<PathBuf> {
    let cleaned = grouping::clean_value(raw);
    if cleaned.is_empty() {
        return None;
    }
    let path = PathBuf::from(cleaned.replace('/', "\\"));
    if path.is_dir() {
        return Some(path);
    }
    if path.is_file() {
        return path.parent().map(Path::to_path_buf);
    }
    None
}

fn looks_like_windows_path(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    for index in 0..bytes.len().saturating_sub(2) {
        let is_drive = bytes[index].is_ascii_alphabetic()
            && bytes[index + 1] == b':'
            && (bytes[index + 2] == b'\\' || bytes[index + 2] == b'/')
            && bytes.get(index + 3) != Some(&b'/')
            && bytes.get(index + 3) != Some(&b'\\');
        let is_unc = bytes[index] == b'\\'
            && bytes.get(index + 1) == Some(&b'\\')
            && bytes.get(index + 2) != Some(&b'\\');
        if !(is_drive || is_unc) {
            continue;
        }
        if index > 0 && bytes[index - 1].is_ascii_alphanumeric() {
            continue;
        }
        let tail = &text[index..];
        let end = tail
            .find(|ch: char| ch == '\r' || ch == '\n' || ch == '\t')
            .unwrap_or(tail.len());
        let mut candidate = tail[..end].trim();
        candidate = candidate.trim_matches(|ch: char| {
            matches!(
                ch,
                ' ' | '"' | '\'' | '，' | '。' | '、' | '；' | '：' | '！' | '？' | ',' | '.' | ';'
            )
        });
        return Some(candidate);
    }
    None
}

fn source_from_clipboard_text(text: &str) -> Option<PathBuf> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }

    if let Some(path) = path_if_dir_or_parent(text) {
        return Some(path);
    }

    let mut candidate_text = text.to_string();
    if candidate_text.to_lowercase().starts_with("file:") {
        let rest = candidate_text[5..].trim_start_matches('/');
        candidate_text = rest.replace("%20", " ");
        if let Some(path) = path_if_dir_or_parent(&candidate_text) {
            return Some(path);
        }
    }

    let candidate = looks_like_windows_path(text)?;
    if let Some(path) = path_if_dir_or_parent(candidate) {
        return Some(path);
    }

    // 路径里带空格时，按空格逐段回退，尽量找到真实存在的最长前缀。
    let mut parts: Vec<&str> = candidate.split(' ').collect();
    while parts.len() > 1 {
        parts.pop();
        let prefix = parts.join(" ");
        if let Some(path) = path_if_dir_or_parent(&prefix) {
            return Some(path);
        }
    }

    let path = PathBuf::from(candidate.replace('/', "\\"));
    path.is_absolute().then_some(path)
}

fn path_if_file(raw: &str) -> Option<PathBuf> {
    let cleaned = grouping::clean_value(raw);
    if cleaned.is_empty() {
        return None;
    }
    let path = PathBuf::from(cleaned.replace('/', "\\"));
    path.is_file().then_some(path)
}

fn file_from_clipboard_text(text: &str) -> Option<PathBuf> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(path) = path_if_file(text) {
        return Some(path);
    }

    let mut candidate_text = text.to_string();
    if candidate_text.to_lowercase().starts_with("file:") {
        let rest = candidate_text[5..].trim_start_matches('/');
        candidate_text = rest.replace("%20", " ");
        if let Some(path) = path_if_file(&candidate_text) {
            return Some(path);
        }
    }

    let candidate = looks_like_windows_path(text)?;
    if let Some(path) = path_if_file(candidate) {
        return Some(path);
    }
    let mut parts: Vec<&str> = candidate.split(' ').collect();
    while parts.len() > 1 {
        parts.pop();
        let prefix = parts.join(" ");
        if let Some(path) = path_if_file(&prefix) {
            return Some(path);
        }
    }
    None
}

#[cfg(windows)]
fn clipboard_source() -> Option<PathBuf> {
    let files: Vec<String> =
        clipboard_win::get_clipboard(clipboard_win::formats::FileList).unwrap_or_default();
    if let Some(path) = files.first().and_then(|item| path_if_dir_or_parent(item)) {
        return Some(path);
    }

    let text: String =
        clipboard_win::get_clipboard(clipboard_win::formats::Unicode).unwrap_or_default();
    source_from_clipboard_text(&text)
}

#[cfg(not(windows))]
fn clipboard_source() -> Option<PathBuf> {
    None
}

/// ReSoBackup 的源文件/分片是文件而不是目录：粘贴时保留文件本身，不退回父目录。
#[cfg(windows)]
fn clipboard_file() -> Option<PathBuf> {
    let files: Vec<String> =
        clipboard_win::get_clipboard(clipboard_win::formats::FileList).unwrap_or_default();
    if let Some(path) = files.first().and_then(|item| path_if_file(item)) {
        return Some(path);
    }

    let text: String =
        clipboard_win::get_clipboard(clipboard_win::formats::Unicode).unwrap_or_default();
    file_from_clipboard_text(&text)
}

#[cfg(not(windows))]
fn clipboard_file() -> Option<PathBuf> {
    None
}

fn select_source(ui: &AppWindow, path: &Path) {
    ui.set_group_source(path.to_string_lossy().to_string().into());
    ui.set_group_status("已选择源目录，点击“开始分组”".into());
}

fn validate_start(ui: &AppWindow) -> Result<(GroupMode, Options), String> {
    let source = grouping::validate_source(&ui.get_group_source())?;
    let mode = if ui.get_group_mode() == 1 {
        GroupMode::YearMonth
    } else {
        GroupMode::Count
    };
    let suffix = if mode == GroupMode::Count {
        ui.get_group_suffix_count().to_string()
    } else {
        ui.get_group_suffix_ym().to_string()
    };
    let prefix = if mode == GroupMode::Count {
        grouping::normalize_prefix(&ui.get_group_prefix())?
    } else {
        "Group".to_string()
    };
    let options = Options {
        mode,
        source: source.clone(),
        recursive: ui.get_group_recursive(),
        suffix,
        per_group: ui.get_group_per().clamp(1, 1_000_000) as usize,
        prefix,
        sort: if ui.get_group_sort() == 1 {
            SortKey::Size
        } else {
            SortKey::Name
        },
        descending: ui.get_group_order() == 1,
    };
    Ok((mode, options))
}

fn start_grouping(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    if ui.get_group_running() {
        return;
    }

    let (mode, options) = match validate_start(&ui) {
        Ok(value) => value,
        Err(message) => {
            ui.set_group_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
            ui.set_group_status(format!("无法开始：{message}").into());
            push_log(weak, message.clone(), 2);
            let dialog_message = if message.starts_with("请填写有效的源目录")
                || message.starts_with("源目录不存在")
            {
                "请填写有效的源目录！"
            } else {
                message.as_str()
            };
            show_error(dialog_message);
            return;
        }
    };

    ui.set_group_source(options.source.to_string_lossy().to_string().into());
    ui.set_group_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    ui.set_group_running(true);
    ui.set_group_status("正在分组，请稍候…".into());

    let start_note = format!(
        "开始分组：源={} 递归={} 模式={:?} 每组={} 后缀={:?} 前缀={:?} 排序={:?} 降序={}",
        options.source.display(),
        options.recursive,
        options.mode,
        options.per_group,
        options.suffix,
        options.prefix,
        options.sort,
        options.descending
    );

    let worker = weak.clone();
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        push_log(&worker, start_note, 0);
        let mut log = {
            let worker = worker.clone();
            move |message: String, level: u8| push_log(&worker, message, i32::from(level))
        };

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            grouping::run(options, &mut log)
        }));

        let succeeded = matches!(&result, Ok(Ok(_)));
        let status = match result {
            Ok(Ok(summary)) => grouping::status_text(mode, &summary),
            Ok(Err(message)) => {
                push_log(&worker, format!("分组失败：{message}"), 2);
                format!("分组失败：{message}")
            }
            Err(_) => {
                push_log(&worker, "分组失败：内部错误（任务已中止）", 2);
                "分组失败：内部错误".to_string()
            }
        };
        push_log(
            &worker,
            format!(
                "分组结束：耗时 {:.2} 秒；结果：{status}",
                started.elapsed().as_secs_f64()
            ),
            if succeeded { 0 } else { 2 },
        );

        let worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker.upgrade() {
                ui.set_group_status(status.into());
                ui.set_group_running(false);
                if succeeded {
                    show_completion();
                }
            }
        });
    });
}

// ===== ⑨ 视频合并：拖入列表 / 读取信息 / 扫描分组 / 逐组勾选 / 执行 =====

#[derive(Clone, Copy)]
enum MergeRowRef {
    Group(usize),
    Item(usize, usize),
    File(usize),
}

static MERGE_PLAN: OnceLock<Mutex<Option<video_merge::Plan>>> = OnceLock::new();
static MERGE_REFS: OnceLock<Mutex<Vec<MergeRowRef>>> = OnceLock::new();
static MERGE_KEY: OnceLock<Mutex<String>> = OnceLock::new();
static MERGE_PARAM_KEY: OnceLock<Mutex<String>> = OnceLock::new();
static VM_FILES: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
static VM_METAS: OnceLock<Mutex<Vec<video_merge::FileMeta>>> = OnceLock::new();
static VM_UNREADABLE: OnceLock<Mutex<usize>> = OnceLock::new();
static VM_SELECTED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
/// ⑨ Shift 连选 / 框选的锚点（当前列表行号）。
static VM_SELECT_ANCHOR: AtomicI32 = AtomicI32::new(-1);
static VM_STOP: OnceLock<AtomicBool> = OnceLock::new();

fn merge_plan() -> &'static Mutex<Option<video_merge::Plan>> {
    MERGE_PLAN.get_or_init(|| Mutex::new(None))
}

fn merge_refs() -> &'static Mutex<Vec<MergeRowRef>> {
    MERGE_REFS.get_or_init(|| Mutex::new(Vec::new()))
}

fn merge_key() -> &'static Mutex<String> {
    MERGE_KEY.get_or_init(|| Mutex::new(String::new()))
}

fn merge_param_key() -> &'static Mutex<String> {
    MERGE_PARAM_KEY.get_or_init(|| Mutex::new(String::new()))
}

fn vm_files() -> &'static Mutex<Vec<PathBuf>> {
    VM_FILES.get_or_init(|| Mutex::new(Vec::new()))
}

fn vm_metas() -> &'static Mutex<Vec<video_merge::FileMeta>> {
    VM_METAS.get_or_init(|| Mutex::new(Vec::new()))
}

fn vm_unreadable() -> &'static Mutex<usize> {
    VM_UNREADABLE.get_or_init(|| Mutex::new(0))
}

fn vm_selected() -> &'static Mutex<HashSet<PathBuf>> {
    VM_SELECTED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn vm_stop() -> &'static AtomicBool {
    VM_STOP.get_or_init(|| AtomicBool::new(false))
}

fn vm_options(ui: &AppWindow) -> Result<video_merge::Options, String> {
    let files = vm_files().lock().unwrap().clone();
    if files.is_empty() {
        return Err("请先添加视频文件。".into());
    }
    let source = files
        .first()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("."));
    Ok(video_merge::Options {
        source,
        output: raw_path(&ui.get_vm_output().to_string()).unwrap_or_default(),
        recursive: ui.get_vm_recursive(),
        move_sources: ui.get_vm_move(),
        dry_run: false,
        skip_long: ui.get_vm_skip_long(),
        single_default: ui.get_vm_single(),
        split_over_gb: ui.get_vm_split_gb(),
        bookmarks: ui.get_vm_bookmarks(),
        move_dir: raw_path(&ui.get_vm_move_dir().to_string()),
    })
}

fn vm_fingerprint(options: &video_merge::Options) -> String {
    let files = vm_files().lock().unwrap();
    let list = files
        .iter()
        .map(|path| path.to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("|");
    format!(
        "{}|{}|{}|{}|{}|{}",
        list,
        options.output.display(),
        options.recursive,
        options.skip_long,
        options.single_default,
        options.move_sources
    )
}

fn vm_param_key(options: &video_merge::Options) -> String {
    let files = vm_files().lock().unwrap();
    let list = files
        .iter()
        .map(|path| path.to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("|");
    format!("{}|{}|{}", list, options.output.display(), options.recursive)
}

fn vm_push_log(
    weak: &slint::Weak<AppWindow>,
    message: impl Into<slint::SharedString>,
    level: i32,
) {
    let weak = weak.clone();
    let time = chrono::Local::now().format("%H:%M:%S").to_string();
    let message = message.into();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let line = make_log_line(time.into(), message, level);
            let model = ui.get_vm_logs();
            // 日志最多 4000 行。直接向 VecModel 追加，避免每来一行都重建
            // 整个日志模型（视频合并会一次写入上千条详细片段信息）。
            if let Some(lines) = model.as_any().downcast_ref::<VecModel<LogLine>>() {
                if lines.row_count() >= 4000 {
                    let remove = lines.row_count() - 3999;
                    for _ in 0..remove {
                        let _ = lines.remove_row(0);
                    }
                }
                let _ = lines.push_row(line);
            } else {
                let mut lines: Vec<LogLine> = model.iter().collect();
                lines.push(line);
                if lines.len() > 4000 {
                    lines.drain(0..lines.len() - 4000);
                }
                ui.set_vm_logs(ModelRc::new(VecModel::from(lines)));
            }
        }
    });
}

fn vm_meta_for(path: &Path) -> Option<video_merge::FileMeta> {
    vm_metas()
        .lock()
        .unwrap()
        .iter()
        .find(|meta| meta.path == path)
        .cloned()
}

fn vm_selected_paths() -> HashSet<PathBuf> {
    vm_selected().lock().unwrap().clone()
}

/// 拖入后、尚未扫描分组：一行一个文件，组别显示「—」，勾选用于移除。
fn vm_refresh_flat(ui: &AppWindow) {
    let files = vm_files().lock().unwrap().clone();
    let selected = vm_selected_paths();
    let mut rows: Vec<MergeRow> = Vec::new();
    let mut refs: Vec<MergeRowRef> = Vec::new();
    for (index, path) in files.iter().enumerate() {
        let name = path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        let meta = vm_meta_for(path);
        let (duration, resolution, fps, codec, audio, size) = match &meta {
            Some(meta) => (
                video_merge::format_duration(meta.duration),
                meta.resolution.clone(),
                meta.fps.clone(),
                meta.codec.clone(),
                meta.audio.clone(),
                video_merge::format_size(meta.size),
            ),
            None => (
                "…".to_string(),
                "…".to_string(),
                "…".to_string(),
                "读取中".to_string(),
                "…".to_string(),
                "…".to_string(),
            ),
        };
        rows.push(MergeRow {
            kind: 1,
            checked: selected.contains(path),
            muted: false,
            group: "—".into(),
            title: name.into(),
            duration: duration.into(),
            resolution: resolution.into(),
            fps: fps.into(),
            codec: codec.into(),
            audio: audio.into(),
            size: size.into(),
            status: if meta.is_some() { "待扫描" } else { "读取中…" }.into(),
            progress: 0,
            speed: "".into(),
        });
        refs.push(MergeRowRef::File(index));
    }
    ui.set_vm_rows(ModelRc::new(VecModel::from(rows)));
    *merge_refs().lock().unwrap() = refs;
    let count = files.len();
    let ready = vm_metas().lock().unwrap().len();
    ui.set_vm_summary(
        format!("共 {count} 个视频 · 已读取 {ready} 个", count = count, ready = ready).into(),
    );
    ui.set_vm_has_plan(false);
}

/// 把计划铺成「组行 + 片段行」，同时记下每行的映射。
fn vm_refresh(ui: &AppWindow, plan: &video_merge::Plan) {
    let mut rows: Vec<MergeRow> = Vec::new();
    let mut refs: Vec<MergeRowRef> = Vec::new();
    for (group_index, group) in plan.groups.iter().enumerate() {
        let all_long = group.items.iter().all(|item| item.too_long);
        let first = group.items.first();
        let total_duration: f64 = group.items.iter().map(|item| item.duration.max(0.0)).sum();
        rows.push(MergeRow {
            kind: 0,
            checked: group.merge,
            muted: all_long,
            group: format!("组{}", group_index + 1).into(),
            title: format!("{} 段", group.items.len()).into(),
            duration: video_merge::format_duration(total_duration).into(),
            resolution: first.map(|item| item.resolution.clone()).unwrap_or_default().into(),
            fps: first.map(|item| item.fps.clone()).unwrap_or_default().into(),
            codec: first.map(|item| item.codec.clone()).unwrap_or_default().into(),
            audio: first.map(|item| item.audio.clone()).unwrap_or_default().into(),
            size: video_merge::format_size(group.items.iter().map(|item| item.size).sum()).into(),
            status: if all_long {
                "均超 5 分钟，已跳过".into()
            } else if group.merge {
                format!("兼容 · 已选 {}", group.included_count()).into()
            } else {
                "兼容 · 未勾选".into()
            },
            progress: 0,
            speed: "".into(),
        });
        refs.push(MergeRowRef::Group(group_index));
        for (item_index, item) in group.items.iter().enumerate() {
            let name = item
                .path
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_else(|| item.path.display().to_string());
            rows.push(MergeRow {
                kind: 1,
                checked: item.include,
                muted: item.too_long,
                group: format!("组{}", group_index + 1).into(),
                title: name.into(),
                duration: video_merge::format_duration(item.duration).into(),
                resolution: item.resolution.clone().into(),
                fps: item.fps.clone().into(),
                codec: item.codec.clone().into(),
                audio: item.audio.clone().into(),
                size: video_merge::format_size(item.size).into(),
                status: if item.too_long {
                    "超 5 分钟，已跳过".into()
                } else if item.include {
                    "可合并".into()
                } else {
                    "未勾选".into()
                },
                progress: 0,
                speed: "".into(),
            });
            refs.push(MergeRowRef::Item(group_index, item_index));
        }
    }
    ui.set_vm_rows(ModelRc::new(VecModel::from(rows)));
    *merge_refs().lock().unwrap() = refs;
    let summary = if plan.groups.is_empty() {
        "没有找到可合并的视频".to_string()
    } else {
        let checked = plan.groups.iter().filter(|group| group.merge).count();
        let included: usize = plan.groups.iter().map(|group| group.included_count()).sum();
        let mut summary = format!(
            "共 {} 组 · 勾选 {} 组 · 参与 {} 段",
            plan.groups.len(),
            checked,
            included
        );
        if plan.skipped_long > 0 {
            summary.push_str(&format!(" · 跳过超长 {} 段", plan.skipped_long));
        }
        summary
    };
    ui.set_vm_summary(summary.into());
    ui.set_vm_has_plan(!plan.groups.is_empty());
}

fn vm_reset_plan() {
    merge_plan().lock().unwrap().take();
    merge_key().lock().unwrap().clear();
    merge_param_key().lock().unwrap().clear();
    merge_refs().lock().unwrap().clear();
}

fn vm_append_files(paths: Vec<PathBuf>) -> usize {
    let mut files = vm_files().lock().unwrap();
    let mut added = 0usize;
    for path in paths {
        if !path.is_file() || !encode::is_video_file(&path) {
            continue;
        }
        if files.iter().any(|item| item == &path) {
            continue;
        }
        files.push(path);
        added += 1;
    }
    added
}

fn vm_status_files(ui: &AppWindow, message: impl Into<slint::SharedString>) {
    ui.set_vm_status(message.into());
}

fn vm_add_paths(weak: &slint::Weak<AppWindow>, paths: Vec<PathBuf>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_vm_running() {
        return;
    }
    if ui.get_vm_loading() {
        vm_status_files(&ui, "正在读取上一批视频，请稍候再添加。");
        return;
    }
    let mut files: Vec<PathBuf> = Vec::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut ignored = 0usize;
    for path in paths {
        if path.is_file() {
            if encode::is_video_file(&path) {
                files.push(path);
            } else {
                ignored += 1;
            }
        } else if path.is_dir() {
            dirs.push(path);
        } else {
            ignored += 1;
        }
    }

    if dirs.is_empty() {
        if files.is_empty() {
            vm_status_files(&ui, format!("没有可添加的视频（忽略 {ignored} 个非视频/无效项）。"));
            return;
        }
        vm_reset_plan();
        let added = vm_append_files(files.clone());
        vm_refresh_flat(&ui);
        ui.set_vm_progress(0);
        ui.set_vm_progress_text("0%".into());
        vm_status_files(&ui, format!("已添加 {added} 个视频，正在读取视频信息…"));
        vm_spawn_probe(weak, files, ignored, true);
        return;
    }

    let recursive = ui.get_vm_recursive();
    ui.set_vm_loading(true);
    ui.set_vm_loading_text("正在读取文件夹… 已扫描 0 项".into());
    ui.set_vm_progress(0);
    ui.set_vm_progress_text("正在扫描文件夹…".into());
    vm_status_files(&ui, "正在读取文件夹中的视频…");
    let worker = weak.clone();
    std::thread::spawn(move || {
        let mut found: Vec<PathBuf> = Vec::new();
        let mut scanned = 0usize;
        let mut last = std::time::Instant::now();
        for dir in &dirs {
            let mut current = 0usize;
            let progress_worker = worker.clone();
            let result = encode::collect_videos_with_progress(dir, recursive, |count| {
                current = count;
                if last.elapsed() >= std::time::Duration::from_millis(120) {
                    last = std::time::Instant::now();
                    let text = format!("正在读取文件夹… 已扫描 {} 项", scanned + current);
                    let ui_worker = progress_worker.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_worker.upgrade() {
                            ui.set_vm_loading_text(text.into());
                        }
                    });
                }
            });
            scanned += current;
            if let Ok(mut videos) = result {
                found.append(&mut videos);
            }
        }
        let found_count = found.len();
        let worker_ui = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker_ui.upgrade() {
                vm_reset_plan();
                let added = vm_append_files(found.clone());
                vm_refresh_flat(&ui);
                if found.is_empty() {
                    ui.set_vm_loading(false);
                    ui.set_vm_loading_text("".into());
                    vm_status_files(
                        &ui,
                        format!(
                            "文件夹中没有找到视频（扫描 {found_count} 个文件，忽略 {ignored} 个非视频/无效项）。"
                        ),
                    );
                } else {
                    let ignored_note = if ignored > 0 {
                        format!("，忽略 {ignored} 个非视频/无效项")
                    } else {
                        String::new()
                    };
                    vm_status_files(
                        &ui,
                        format!("文件夹中读取到 {found_count} 个视频，新增 {added} 个{ignored_note}；正在读取视频信息…"),
                    );
                    vm_spawn_probe(&worker_ui, found, 0, true);
                }
            }
        });
    });
}

/// 后台逐文件读取 ffprobe，读完后按需自动扫描分组并播放提示音。
fn vm_spawn_probe(
    weak: &slint::Weak<AppWindow>,
    targets: Vec<PathBuf>,
    ignored: usize,
    auto_scan: bool,
) {
    if targets.is_empty() {
        return;
    }
    let Some(ui) = weak.upgrade() else { return; };
    ui.set_vm_loading(true);
    ui.set_vm_progress(0);
    ui.set_vm_progress_text(format!("0/{}", targets.len()).into());
    let worker = weak.clone();
    std::thread::spawn(move || {
        let total = targets.len();
        let progress_worker = worker.clone();
        let (metas, unreadable) = video_merge::probe_files(&targets, |done, total| {
            let percent = if total == 0 { 0 } else { (done * 100 / total) as i32 };
            let text = format!("{done}/{total}");
            let ui_worker = progress_worker.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_worker.upgrade() {
                    ui.set_vm_progress(percent);
                    ui.set_vm_progress_text(text.into());
                    ui.set_vm_loading_text(format!("正在读取视频信息…  {done}/{total}").into());
                }
            });
        });
        {
            let mut all = vm_metas().lock().unwrap();
            all.retain(|meta| !targets.contains(&meta.path));
            all.extend(metas.iter().cloned());
            *vm_unreadable().lock().unwrap() += unreadable;
        }
        let worker_ui = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker_ui.upgrade() {
                vm_refresh_flat(&ui);
                ui.set_vm_loading(false);
                ui.set_vm_loading_text("".into());
                ui.set_vm_progress(0);
                ui.set_vm_progress_text("0%（0/0）".into());
                let skipped = if ignored > 0 {
                    format!("，忽略 {ignored} 个非视频/无效项")
                } else {
                    String::new()
                };
                if unreadable > 0 {
                    ui.set_vm_status(
                        format!("视频信息读取完成：{total} 个中 {unreadable} 个无法读取{skipped}。")
                            .into(),
                    );
                } else {
                    ui.set_vm_status(
                        format!("视频信息读取完成：{total} 个视频{skipped}。").into(),
                    );
                }
                if auto_scan && total > unreadable {
                    vm_scan(&worker_ui, false);
                } else if ui.get_vm_done_sound() {
                    play_done_sound();
                }
            }
        });
    });
}

fn vm_remove_selected(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_vm_running() || ui.get_vm_loading() {
        return;
    }
    let remove: HashSet<PathBuf> = {
        let guard = merge_plan().lock().unwrap();
        match guard.as_ref() {
            // 扫描后以计划里的勾选为准；扫描前按文件列表复选框。
            Some(plan) => plan
                .groups
                .iter()
                .flat_map(|group| group.items.iter())
                .filter(|item| item.include)
                .map(|item| item.path.clone())
                .collect(),
            None => vm_selected_paths(),
        }
    };
    if remove.is_empty() {
        ui.set_vm_status("没有勾选要移除的视频。".into());
        return;
    }
    let before = vm_files().lock().unwrap().len();
    vm_files().lock().unwrap().retain(|path| !remove.contains(path));
    vm_metas().lock().unwrap().retain(|meta| !remove.contains(&meta.path));
    vm_selected().lock().unwrap().retain(|path| !remove.contains(path));
    VM_SELECT_ANCHOR.store(-1, Ordering::SeqCst);
    vm_reset_plan();
    vm_refresh_flat(&ui);
    ui.set_vm_progress(0);
    ui.set_vm_progress_text("0%".into());
    ui.set_vm_status(format!("已移除 {} 个视频。", before - vm_files().lock().unwrap().len()).into());
}

fn vm_clear_list(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_vm_running() {
        return;
    }
    vm_files().lock().unwrap().clear();
    vm_metas().lock().unwrap().clear();
    *vm_unreadable().lock().unwrap() = 0;
    vm_selected().lock().unwrap().clear();
    VM_SELECT_ANCHOR.store(-1, Ordering::SeqCst);
    vm_reset_plan();
    ui.set_vm_rows(ModelRc::new(VecModel::from(Vec::<MergeRow>::new())));
    ui.set_vm_summary("尚未添加视频".into());
    ui.set_vm_has_plan(false);
    ui.set_vm_loading(false);
    ui.set_vm_progress(0);
    ui.set_vm_progress_text("0%".into());
    ui.set_vm_status("待处理视频列表已清空。".into());
}

fn vm_redetect(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_vm_running() || ui.get_vm_loading() {
        return;
    }
    let files = vm_files().lock().unwrap().clone();
    if files.is_empty() {
        return;
    }
    vm_metas().lock().unwrap().clear();
    *vm_unreadable().lock().unwrap() = 0;
    vm_reset_plan();
    vm_refresh_flat(&ui);
    ui.set_vm_status("正在重新检测视频信息…".into());
    vm_spawn_probe(weak, files, 0, true);
}

fn vm_scan(weak: &slint::Weak<AppWindow>, then_run: bool) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_vm_running() || ui.get_vm_loading() {
        return;
    }
    let mut files = vm_files().lock().unwrap().clone();
    if files.is_empty() {
        show_warning("请先添加视频文件。");
        return;
    }
    let before_prune = files.len();
    files.retain(|path| path.is_file());
    if files.len() != before_prune {
        let keep: HashSet<PathBuf> = files.iter().cloned().collect();
        *vm_files().lock().unwrap() = files.clone();
        vm_metas().lock().unwrap().retain(|meta| keep.contains(&meta.path));
        vm_selected().lock().unwrap().retain(|path| keep.contains(path));
        vm_refresh_flat(&ui);
        if files.is_empty() {
            ui.set_vm_summary("列表中的视频已不存在".into());
            show_warning("列表里的视频路径都已不存在（可能已被移动），已自动清理。请重新添加视频。");
            return;
        }
        ui.set_vm_status(
            format!(
                "已自动清理 {} 个不存在/已移动的路径，继续扫描剩余 {} 个视频。",
                before_prune - files.len(),
                files.len()
            )
            .into(),
        );
    }
    let options = match vm_options(&ui) {
        Ok(options) => options,
        Err(message) => {
            show_error(&message);
            return;
        }
    };
    let key = vm_fingerprint(&options);
    let param_key = vm_param_key(&options);
    let same_params = *merge_param_key().lock().unwrap() == param_key;
    let (prefs, prev) = if same_params {
        let guard = merge_plan().lock().unwrap();
        match guard.as_ref() {
            Some(plan) => (plan.prefs(), Some(plan.clone())),
            None => (Default::default(), None),
        }
    } else {
        (Default::default(), None)
    };

    let missing: Vec<PathBuf> = {
        let metas = vm_metas().lock().unwrap();
        files
            .iter()
            .filter(|path| !metas.iter().any(|meta| &meta.path == *path))
            .cloned()
            .collect()
    };
    ui.set_vm_loading(true);
    ui.set_vm_loading_text(if missing.is_empty() {
        "正在分组…".to_string()
    } else {
        format!("正在读取视频信息… 0/{}", missing.len())
    }.into());
    ui.set_vm_progress(0);
    ui.set_vm_progress_text("0%".into());
    ui.set_vm_status(if then_run {
        "正在扫描分组…".to_string()
    } else {
        "正在读取视频参数并分组…".to_string()
    }.into());
    ui.set_vm_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));

    let worker = weak.clone();
    std::thread::spawn(move || {
        let logger = worker.clone();
        let mut log =
            move |message: String, level: u8| vm_push_log(&logger, message, i32::from(level));

        if !missing.is_empty() {
            let progress_worker = worker.clone();
            let missing_total = missing.len();
            let (new_metas, unreadable) = video_merge::probe_files(&missing, |done, total| {
                let percent = if total == 0 { 0 } else { (done * 60 / total) as i32 };
                let text = format!("读取信息 {done}/{total}");
                let ui_worker = progress_worker.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_worker.upgrade() {
                        ui.set_vm_progress(percent);
                        ui.set_vm_progress_text(text.clone().into());
                        ui.set_vm_loading_text(format!("正在读取视频信息…  {done}/{total}").into());
                    }
                });
            });
            let mut all = vm_metas().lock().unwrap();
            all.retain(|meta| !missing.contains(&meta.path));
            all.extend(new_metas);
            *vm_unreadable().lock().unwrap() += unreadable;
            if unreadable > 0 {
                log(
                    format!("{unreadable}/{missing_total} 个文件无法读取视频参数，已跳过。"),
                    2,
                );
            }
        }

        let metas = vm_metas().lock().unwrap().clone();
        let unreadable = *vm_unreadable().lock().unwrap();
        let scan_worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = scan_worker.upgrade() {
                ui.set_vm_progress(70);
                ui.set_vm_progress_text("分组中…".into());
                ui.set_vm_loading_text("正在按编码 / 分辨率 / 帧率 / 音轨分组…".into());
            }
        });
        let planned = video_merge::plan_probed(&options, &metas, unreadable, &prefs, prev.as_ref(), &mut log);
        let plan = match planned {
            Ok(plan) => plan,
            Err(message) => {
                vm_push_log(&worker, format!("扫描失败：{message}"), 2);
                let worker_ui = worker.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = worker_ui.upgrade() {
                        ui.set_vm_loading(false);
                        ui.set_vm_running(false);
                        ui.set_vm_status(format!("扫描失败：{message}").into());
                        show_error(&message);
                    }
                });
                return;
            }
        };

        let plan_for_ui = plan.clone();
        let worker_ui = worker.clone();
        let key_ui = key.clone();
        let param_ui = param_key.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker_ui.upgrade() {
                *merge_key().lock().unwrap() = key_ui;
                *merge_param_key().lock().unwrap() = param_ui;
                *merge_plan().lock().unwrap() = Some(plan_for_ui.clone());
                ui.set_vm_loading(false);
                ui.set_vm_progress(0);
                ui.set_vm_progress_text("0%（0/0）".into());
                vm_refresh(&ui, &plan_for_ui);
                let status = if plan_for_ui.groups.is_empty() {
                    "没有找到可合并的视频。".to_string()
                } else {
                    format!(
                        "扫描完成：{} 组，已勾选 {} 组。",
                        plan_for_ui.groups.len(),
                        plan_for_ui.runnable_groups()
                    )
                };
                ui.set_vm_status(status.into());
                if then_run {
                    ui.set_vm_running(true);
                    ui.set_vm_progress(0);
                    ui.set_vm_progress_text("0%".into());
                    ui.set_vm_status("正在合并…".into());
                }
            }
        });

        if then_run {
            if plan.runnable_groups() == 0 {
                let worker_ui = worker.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = worker_ui.upgrade() {
                        ui.set_vm_status("没有选中任何要合并的分组。".into());
                        show_warning("没有选中任何要合并的分组。\n单文件组需要勾选「单文件组也单独输出」。");
                    }
                });
                return;
            }
            vm_execute_plan(worker.clone(), plan, options, key, param_key);
        }
    });
}

/// 真正执行：在后台线程跑，结束后刷新列表与状态。
fn vm_execute_plan(
    worker: slint::Weak<AppWindow>,
    plan: video_merge::Plan,
    options: video_merge::Options,
    key: String,
    param_key: String,
) {
    vm_stop().store(false, Ordering::SeqCst);
    let logger = worker.clone();
    let mut log =
        move |message: String, level: u8| vm_push_log(&logger, message, i32::from(level));
    let moved = options.move_sources;
    let progress_worker = worker.clone();
    let mut on_group = move |progress: video_merge::MergeProgress| {
        let text = if progress.total_groups == 0 {
            format!("{}%", progress.percent)
        } else {
            format!(
                "组 {}/{} · 片段 {}/{} · 组内 {}% · 总 {}%{}",
                progress.group_index.max(progress.done_groups),
                progress.total_groups,
                progress.done_items,
                progress.total_items,
                progress.group_percent,
                progress.percent,
                if progress.speed.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", progress.speed)
                }
            )
        };
        let ui_worker = progress_worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_worker.upgrade() {
                ui.set_vm_progress(progress.percent.clamp(0, 100));
                ui.set_vm_progress_text(text.into());
            }
        });
    };
    let result = video_merge::execute_with_progress(
        &plan,
        &options,
        &mut log,
        &mut on_group,
        vm_stop(),
    );
    let plan_after = Some(plan);
    let worker_ui = worker.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = worker_ui.upgrade() else { return; };
        let mut moved_any = false;
        if let Ok(summary) = &result {
            if moved && !summary.moved_paths.is_empty() {
                let moved_set: HashSet<PathBuf> = summary.moved_paths.iter().cloned().collect();
                vm_files().lock().unwrap().retain(|path| !moved_set.contains(path));
                vm_metas().lock().unwrap().retain(|meta| !moved_set.contains(&meta.path));
                vm_selected().lock().unwrap().retain(|path| !moved_set.contains(path));
                merge_plan().lock().unwrap().take();
                vm_refresh_flat(&ui);
                ui.set_vm_summary(
                    format!(
                        "已移除 {} 个已合并源文件 · 剩余 {} 个视频",
                        summary.moved_paths.len(),
                        vm_files().lock().unwrap().len()
                    )
                    .into(),
                );
                moved_any = true;
            }
        }
        if !moved_any {
            if let Some(plan) = &plan_after {
                *merge_key().lock().unwrap() = key;
                *merge_param_key().lock().unwrap() = param_key;
                *merge_plan().lock().unwrap() = Some(plan.clone());
                vm_refresh(&ui, plan);
            }
        }
        ui.set_vm_running(false);
        ui.set_vm_loading(false);
        match result {
            Ok(summary) => {
                ui.set_vm_progress(100);
                ui.set_vm_progress_text("100%（已完成）".into());
                let mut status = format!(
                    "完成：{} 组，生成 {} 个文件（单文件 {}），失败 {} 个",
                    summary.groups, summary.outputs, summary.singles, summary.failed
                );
                if summary.split_groups > 0 {
                    status.push_str(&format!(" · 超 1G 分段 {} 组", summary.split_groups));
                }
                if summary.retried > 0 {
                    status.push_str(&format!(" · 重整重试 {} 组", summary.retried));
                }
                if summary.moved > 0 {
                    status.push_str(&format!(" · 移动源文件 {}", summary.moved));
                }
                if summary.move_failed > 0 {
                    status.push_str(&format!(" · 移动失败 {}", summary.move_failed));
                }
                if summary.failed > 0 {
                    status.push_str(" · 失败项未移动");
                }
                ui.set_vm_status(status.clone().into());
                if ui.get_vm_done_sound() {
                    play_done_sound();
                }
                if summary.failed > 0 {
                    show_warning(&format!("{status}\n有失败项，失败组源文件未移动；详情见日志。"));
                } else {
                    show_info("完成", &format!("{status}\n详情见日志。"));
                }
            }
            Err(message) => {
                if message.contains("已停止") {
                    ui.set_vm_status("已停止合并。".into());
                } else {
                    ui.set_vm_status(format!("合并失败：{message}").into());
                    show_error(&message);
                }
            }
        }
    });
}

fn vm_start(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_vm_running() {
        return;
    }
    if ui.get_vm_loading() {
        ui.set_vm_status("正在读取视频信息，请稍候…".into());
        return;
    }
    let options = match vm_options(&ui) {
        Ok(options) => options,
        Err(message) => {
            show_error(&message);
            return;
        }
    };
    let key = vm_fingerprint(&options);
    let plan = merge_plan().lock().unwrap().clone();
    match plan {
        Some(plan) if *merge_key().lock().unwrap() == key && !plan.groups.is_empty() => {
            if plan.runnable_groups() == 0 {
                show_warning("没有选中任何要合并的分组。\n请先勾选要合并的组。");
                return;
            }
            let param_key = vm_param_key(&options);
            if let Some(message) = merge_space_warning(&plan, &options) {
                request_confirm(
                    &message,
                    PendingAction::MergeRun(Box::new(MergeRun {
                        plan,
                        options,
                        key,
                        param_key,
                    })),
                );
                return;
            }
            ui.set_vm_running(true);
            ui.set_vm_progress(0);
            ui.set_vm_progress_text("0%".into());
            ui.set_vm_status("正在合并…".into());
            let worker = weak.clone();
            std::thread::spawn(move || vm_execute_plan(worker, plan, options, key, param_key));
        }
        _ => vm_scan(weak, true),
    }
}

/// 空间预检：只返回需要用户确认的提示，够用就返回 None。
fn merge_space_warning(plan: &video_merge::Plan, options: &video_merge::Options) -> Option<String> {
    let (reports, _) = video_merge::check_space(plan, options);
    let short: Vec<&video_merge::SpaceReport> = reports.iter().filter(|item| !item.ok).collect();
    if short.is_empty() {
        return None;
    }
    let mut message = String::from("预计成品超出磁盘剩余空间：\n");
    for report in short {
        message.push_str(&format!(
            "· {} 需要 {}，可用 {}\n",
            report.target.display(),
            video_merge::format_size(report.need),
            video_merge::format_size(report.free.unwrap_or(0))
        ));
    }
    message.push_str("\n继续执行？");
    Some(message)
}

fn vm_row_height(row: &MergeRowRef) -> f32 {
    match row {
        MergeRowRef::Group(_) => 34.0,
        _ => 40.0,
    }
}

/// 框选末端：按 34px 组头 / 40px 数据行累计高度换算行号。
fn vm_range_end(start: usize, delta_y: f32) -> usize {
    let refs = merge_refs().lock().unwrap();
    if refs.is_empty() {
        return start;
    }
    let start = start.min(refs.len() - 1);
    if delta_y >= 0.0 {
        let mut acc = 0.0;
        let mut end = start;
        for index in start + 1..refs.len() {
            acc += vm_row_height(&refs[index - 1]);
            if acc <= delta_y + 1.0 {
                end = index;
            } else {
                break;
            }
        }
        end
    } else {
        let mut acc = 0.0;
        let mut end = start;
        for index in (0..start).rev() {
            acc += vm_row_height(&refs[index]);
            if acc <= -delta_y + 1.0 {
                end = index;
            } else {
                break;
            }
        }
        end
    }
}

/// 把连续行范围应用到当前列表；组头行跳过，只改片段参与状态。
fn vm_apply_selection(ui: &AppWindow, low: usize, high: usize, clear: bool) {
    let refs = merge_refs().lock().unwrap().clone();
    if refs.is_empty() {
        return;
    }
    let low = low.min(refs.len() - 1);
    let high = high.min(refs.len() - 1);
    let (low, high) = if low <= high {
        (low, high)
    } else {
        (high, low)
    };
    let has_plan = merge_plan().lock().unwrap().is_some();
    if has_plan {
        let mut guard = merge_plan().lock().unwrap();
        let Some(plan) = guard.as_mut() else { return; };
        if clear {
            for group in plan.groups.iter_mut() {
                group.merge = false;
                for item in group.items.iter_mut() {
                    item.include = false;
                }
            }
        }
        let mut touched = HashSet::new();
        for row in &refs[low..=high] {
            if let MergeRowRef::Item(group_index, item_index) = row {
                if let Some(group) = plan.groups.get_mut(*group_index) {
                    if let Some(item) = group.items.get_mut(*item_index) {
                        if !item.too_long {
                            item.include = true;
                            touched.insert(*group_index);
                        }
                    }
                }
            }
        }
        for group_index in touched {
            if let Some(group) = plan.groups.get_mut(group_index) {
                group.merge = group.items.iter().any(|item| item.include);
            }
        }
        vm_refresh(ui, plan);
    } else {
        let files = vm_files().lock().unwrap().clone();
        let mut picked = vm_selected().lock().unwrap();
        if clear {
            picked.clear();
        }
        for row in &refs[low..=high] {
            if let MergeRowRef::File(file_index) = row {
                if let Some(path) = files.get(*file_index) {
                    picked.insert(path.clone());
                }
            }
        }
        drop(picked);
        vm_refresh_flat(ui);
    }
}

/// ⑨ 行体左击：组头整组开关；片段行普通单选 / Ctrl 切换 / Shift 连选。
fn vm_select_click(weak: &slint::Weak<AppWindow>, index: usize, ctrl: bool, shift: bool) {
    let Some(ui) = weak.upgrade() else { return; };
    let refs = merge_refs().lock().unwrap().clone();
    let Some(row) = refs.get(index).copied() else { return; };
    if matches!(row, MergeRowRef::Group(_)) {
        vm_toggle(weak, index);
        VM_SELECT_ANCHOR.store(index as i32, Ordering::SeqCst);
        return;
    }
    if shift {
        let anchor = VM_SELECT_ANCHOR.load(Ordering::SeqCst);
        let anchor = if anchor >= 0 && (anchor as usize) < refs.len() {
            anchor as usize
        } else {
            index
        };
        vm_apply_selection(&ui, anchor.min(index), anchor.max(index), false);
        return;
    }
    if ctrl {
        vm_toggle(weak, index);
    } else {
        vm_apply_selection(&ui, index, index, true);
    }
    VM_SELECT_ANCHOR.store(index as i32, Ordering::SeqCst);
}

/// ⑨ 框选：起始行 + 纵向位移 -> 连续行范围；组头行只作为范围边界。
fn vm_select_range(weak: &slint::Weak<AppWindow>, start: usize, delta_y: f32, ctrl: bool, shift: bool) {
    let Some(ui) = weak.upgrade() else { return; };
    let refs = merge_refs().lock().unwrap().clone();
    if refs.is_empty() {
        return;
    }
    let start = start.min(refs.len() - 1);
    let end = vm_range_end(start, delta_y);
    if shift {
        let anchor = VM_SELECT_ANCHOR.load(Ordering::SeqCst);
        let anchor = if anchor >= 0 && (anchor as usize) < refs.len() {
            anchor as usize
        } else {
            start
        };
        vm_apply_selection(&ui, anchor.min(end), anchor.max(end), false);
    } else {
        vm_apply_selection(&ui, start.min(end), start.max(end), !ctrl);
        VM_SELECT_ANCHOR.store(start as i32, Ordering::SeqCst);
    }
}

fn vm_toggle(weak: &slint::Weak<AppWindow>, index: usize) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_vm_running() || ui.get_vm_loading() {
        return;
    }
    let Some(row) = merge_refs().lock().unwrap().get(index).copied() else {
        return;
    };
    if let MergeRowRef::File(file_index) = row {
        let path = vm_files().lock().unwrap().get(file_index).cloned();
        if let Some(path) = path {
            let mut selected = vm_selected().lock().unwrap();
            if !selected.remove(&path) {
                selected.insert(path);
            }
        }
        vm_refresh_flat(&ui);
        return;
    }
    let mut guard = merge_plan().lock().unwrap();
    let Some(plan) = guard.as_mut() else { return; };
    let changed = match row {
        MergeRowRef::Group(group) => plan.toggle_group(group),
        MergeRowRef::Item(group, item) => plan.toggle_item(group, item),
        MergeRowRef::File(_) => false,
    };
    if !changed {
        let message = match row {
            MergeRowRef::Group(group) => plan.groups[group]
                .items
                .iter()
                .all(|item| item.too_long)
                .then(|| "该组片段均超过 5 分钟，当前已开启「跳过 5 分钟以上的视频」".to_string()),
            MergeRowRef::Item(group, item) => plan.groups[group].items[item]
                .too_long
                .then(|| {
                    "该片段超过 5 分钟，取消勾选「跳过 5 分钟以上的视频」后才能参与合并"
                        .to_string()
                }),
            MergeRowRef::File(_) => None,
        };
        if let Some(message) = message {
            ui.set_vm_status(message.into());
        }
        return;
    }
    vm_refresh(&ui, plan);
}

fn vm_set_all(weak: &slint::Weak<AppWindow>, flag: bool) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_vm_running() {
        return;
    }
    let mut guard = merge_plan().lock().unwrap();
    let Some(plan) = guard.as_mut() else { return; };
    plan.set_all(flag);
    vm_refresh(&ui, plan);
}

fn vm_add_files_dialog(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_vm_running() || ui.get_vm_loading() {
        return;
    }
    let picked = rfd::FileDialog::new()
        .set_title("添加视频文件")
        .add_filter("视频文件", &["mp4", "mkv", "mov", "avi", "ts", "flv", "wmv", "webm", "m4v", "mpg", "mpeg", "m2ts", "mts"])
        .pick_files();
    if let Some(files) = picked {
        vm_add_paths(weak, files);
    }
}

fn vm_add_folder_dialog(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_vm_running() || ui.get_vm_loading() {
        return;
    }
    if let Some(folder) = rfd::FileDialog::new().set_title("添加视频文件夹").pick_folder() {
        vm_add_paths(weak, vec![folder]);
    }
}

#[derive(Clone, Copy)]
struct WindowState {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

fn window_state_path() -> Option<PathBuf> {
    let path = hash_config_dir().join("window.json");
    // 旧版窗口状态写在 FileToolboxRust（没有短横线）下：迁移一次，之后只用统一目录。
    if !path.is_file() {
        let legacy = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("FileToolboxRust")
            .join("window.json");
        if legacy.is_file() {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::copy(&legacy, &path);
        }
    }
    Some(path)
}

fn load_window_state() -> Option<WindowState> {
    let text = std::fs::read_to_string(window_state_path()?).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(WindowState {
        x: value.get("x")?.as_i64()? as i32,
        y: value.get("y")?.as_i64()? as i32,
        width: value.get("width")?.as_u64()? as u32,
        height: value.get("height")?.as_u64()? as u32,
    })
}

fn save_window_state(state: WindowState) {
    let Some(path) = window_state_path() else { return; };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let value = serde_json::json!({
        "x": state.x,
        "y": state.y,
        "width": state.width,
        "height": state.height,
    });
    let _ = std::fs::write(path, value.to_string());
}

fn current_window_state(ui: &AppWindow) -> WindowState {
    let position = ui.window().position();
    let size = ui.window().size();
    WindowState {
        x: position.x,
        y: position.y,
        width: size.width,
        height: size.height,
    }
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct WinRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[cfg(windows)]
unsafe extern "system" {
    fn MonitorFromRect(rect: *const WinRect, flags: u32) -> isize;
    fn GetSystemMetrics(index: i32) -> i32;
    fn SystemParametersInfoW(action: u32, param: u32, value: *mut WinRect, win_ini: u32) -> i32;
}

/// 恢复上次窗口位置/尺寸；若保存的窗口落在已断开的副屏上，
/// 退回主屏居中，避免双屏变单屏后窗口跑到屏幕外。
#[cfg(windows)]
fn restore_window_state(ui: &AppWindow) {
    let Some(state) = load_window_state() else { return; };
    const MONITOR_DEFAULTTONULL: u32 = 0;
    const SPI_GETWORKAREA: u32 = 0x0030;

    let mut width = state.width.clamp(900, 10000);
    let mut height = state.height.clamp(620, 10000);
    let mut work = WinRect::default();
    let has_work = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work, 0) } != 0;
    if !has_work {
        work.right = unsafe { GetSystemMetrics(0) }.max(1280);
        work.bottom = unsafe { GetSystemMetrics(1) }.max(720);
    }
    let work_width = (work.right - work.left).max(900);
    let work_height = (work.bottom - work.top).max(620);
    if width > work_width as u32 {
        width = (work_width as u32).saturating_sub(48).max(900);
    }
    if height > work_height as u32 {
        height = (work_height as u32).saturating_sub(48).max(620);
    }

    let saved = WinRect {
        left: state.x,
        top: state.y,
        right: state.x.saturating_add(width as i32),
        bottom: state.y.saturating_add(height as i32),
    };
    let monitor = unsafe { MonitorFromRect(&saved, MONITOR_DEFAULTTONULL) };
    let (mut x, mut y) = (state.x, state.y);
    if monitor == 0 {
        x = work.left + (work_width - width as i32) / 2;
        y = work.top + (work_height - height as i32) / 2;
    } else {
        let vx = unsafe { GetSystemMetrics(76) };
        let vy = unsafe { GetSystemMetrics(77) };
        let vw = unsafe { GetSystemMetrics(78) };
        let vh = unsafe { GetSystemMetrics(79) };
        if vw > 0 && vh > 0 {
            x = x.clamp(vx, vx + vw - width as i32);
            y = y.clamp(vy, vy + vh - height as i32);
        }
    }
    ui.window().set_size(slint::PhysicalSize::new(width, height));
    ui.window().set_position(slint::PhysicalPosition::new(x, y));
}

#[cfg(not(windows))]
fn restore_window_state(_ui: &AppWindow) {}

// ---------------------------------------------------------------------------
// 常用工具：侧栏「常用」组 + 页头收藏星
// 收藏的页码存在 %APPDATA%\FileToolbox-Rust\favorites.txt（一行一个页码）；
// 展示与落盘都按工具固定序号（导航数组顺序）排列，与添加先后无关。
// ---------------------------------------------------------------------------

static FAVORITES: OnceLock<Mutex<Vec<i32>>> = OnceLock::new();

fn favorites_path() -> PathBuf {
    hash_config_dir().join("favorites.txt")
}

fn load_favorites() -> Vec<i32> {
    std::fs::read_to_string(favorites_path())
        .map(|text| {
            text.lines()
                .filter_map(|line| line.trim().parse::<i32>().ok())
                .filter(|page| (0..=22).contains(page))
                .collect()
        })
        .unwrap_or_default()
}

fn save_favorites(pages: &[i32]) {
    let _ = std::fs::create_dir_all(hash_config_dir());
    let text: String = pages.iter().map(|page| format!("{page}\n")).collect();
    let _ = std::fs::write(favorites_path(), text);
}

/// 工具目录（序号 / 名称 / 页码）以界面里的导航数组为准，不在这里另抄一份。
fn nav_catalog(ui: &AppWindow) -> Vec<NavEntry> {
    let groups = [
        ui.get_organize(),
        ui.get_media(),
        ui.get_image(),
        ui.get_text(),
        ui.get_backup(),
    ];
    let mut catalog = Vec::new();
    for group in groups {
        for entry in group.iter() {
            catalog.push(NavEntry {
                num: entry.num.clone(),
                label: entry.label.clone(),
                page: entry.page,
            });
        }
    }
    catalog
}

/// 页码 → 是否收藏；长度固定 23（页码 0..22 直接当下标用）。
fn favorite_mask(pages: &[i32]) -> Vec<bool> {
    let mut mask = vec![false; 23];
    for page in pages {
        if let Some(slot) = mask.get_mut(*page as usize) {
            *slot = true;
        }
    }
    mask
}

/// 收藏页码按工具目录顺序（固定序号）排列；目录里找不到的页码排最后。
fn sort_pages_by_catalog(pages: &mut [i32], catalog: &[NavEntry]) {
    pages.sort_by_key(|page| {
        catalog
            .iter()
            .position(|entry| entry.page == *page)
            .unwrap_or(usize::MAX)
    });
}

/// 收藏统一按工具固定序号（导航数组里的顺序）排列，与收藏先后无关。
fn sort_favorite_pages(ui: &AppWindow, pages: &mut [i32]) {
    let catalog = nav_catalog(ui);
    sort_pages_by_catalog(pages, &catalog);
}

/// 把收藏同步到界面：侧栏「常用」组（按固定序号）+ 星标遮挡表。
fn apply_favorites(ui: &AppWindow, pages: &[i32]) {
    let catalog = nav_catalog(ui);
    let mut ordered = pages.to_vec();
    sort_pages_by_catalog(&mut ordered, &catalog);
    let entries: Vec<NavEntry> = ordered
        .iter()
        .filter_map(|page| catalog.iter().find(|entry| entry.page == *page).cloned())
        .collect();
    ui.set_favorites(ModelRc::new(VecModel::from(entries)));
    ui.global::<Favorites>()
        .set_mask(ModelRc::new(VecModel::from(favorite_mask(pages))));
}

fn toggle_favorite(ui: &AppWindow, page: i32) {
    if !(0..=22).contains(&page) {
        return;
    }
    let mut pages = FAVORITES
        .get_or_init(|| Mutex::new(load_favorites()))
        .lock()
        .unwrap();
    match pages.iter().position(|saved| *saved == page) {
        Some(index) => {
            pages.remove(index);
        }
        None => pages.push(page),
    }
    sort_favorite_pages(ui, &mut *pages);
    save_favorites(&pages);
    let snapshot = pages.clone();
    drop(pages);
    apply_favorites(ui, &snapshot);
}

fn setup_favorites(ui: &AppWindow) {
    let pages = FAVORITES
        .get_or_init(|| Mutex::new(load_favorites()))
        .lock()
        .unwrap()
        .clone();
    apply_favorites(ui, &pages);
    ui.global::<Nav>().set_current_page(ui.get_current_page());

    let weak = ui.as_weak();
    ui.global::<Favorites>().on_toggle(move |page| {
        if let Some(ui) = weak.upgrade() {
            toggle_favorite(&ui, page);
        }
    });
}

/// 4K 显示器 + 系统未缩放时，Slint 不会自动放大界面，这里补一个缩放因子。
/// 用户显式设置 SLINT_SCALE_FACTOR 时完全尊重用户的选择。
#[cfg(windows)]
fn auto_scale_for_4k() {
    if std::env::var_os("SLINT_SCALE_FACTOR").is_some() {
        return;
    }
    unsafe extern "system" {
        fn SetProcessDPIAware() -> i32;
        fn GetSystemMetrics(index: i32) -> i32;
        fn GetDpiForSystem() -> u32;
    }
    unsafe {
        let _ = SetProcessDPIAware();
        let width = GetSystemMetrics(0);
        let dpi = GetDpiForSystem();
        if width >= 2560 && dpi < 120 {
            std::env::set_var("SLINT_SCALE_FACTOR", "1.5");
        }
    }
}

/// 拖放落下时的鼠标屏幕坐标（物理像素）；winit 0.30 不在 DroppedFile 里带坐标。
#[cfg(target_os = "windows")]
#[repr(C)]
#[derive(Default)]
struct NativePoint {
    x: i32,
    y: i32,
}

#[cfg(target_os = "windows")]
fn cursor_screen_position() -> Option<(i32, i32)> {
    unsafe extern "system" {
        fn GetCursorPos(point: *mut NativePoint) -> i32;
    }
    let mut point = NativePoint::default();
    if unsafe { GetCursorPos(&mut point) } != 0 {
        Some((point.x, point.y))
    } else {
        None
    }
}

fn change_roots_path() -> PathBuf {
    hash_config_dir().join("change_roots.txt")
}

fn duplicate_config_path(name: &str) -> PathBuf {
    hash_config_dir().join(name)
}

fn read_line_list(name: &str) -> Vec<String> {
    let Ok(text) = fs::read_to_string(duplicate_config_path(name)) else {
        return Vec::new();
    };
    let mut values = Vec::new();
    for line in text.lines() {
        let value = line.trim();
        if value.is_empty() || values.iter().any(|item: &String| item.eq_ignore_ascii_case(value)) {
            continue;
        }
        values.push(value.to_string());
    }
    values
}

fn write_line_list(name: &str, values: &[String]) -> Result<(), String> {
    fs::write(duplicate_config_path(name), values.join("\n"))
        .map_err(|error| format!("保存重复分析配置失败：{error}"))
}

fn load_dup_paths() -> Vec<String> {
    read_line_list("duplicate_roots.txt")
}

fn normalize_dup_paths(values: &[String]) -> Vec<String> {
    let mut paths = Vec::new();
    for raw in values {
        let value = raw.trim().trim_matches('"');
        if value.is_empty() || paths.iter().any(|item: &String| item.eq_ignore_ascii_case(value)) {
            continue;
        }
        paths.push(value.to_string());
    }
    paths
}

fn dup_path_disks(paths: &[String]) -> Vec<String> {
    let mut disks = Vec::new();
    for path in paths {
        let disk = duplicates::disk_of_path(path);
        if !disk.is_empty() && !disks.iter().any(|item: &String| item.eq_ignore_ascii_case(&disk)) {
            disks.push(disk);
        }
    }
    disks
}

fn set_dup_path_models(ui: &AppWindow, paths: &[String]) {
    let mut visible = paths.to_vec();
    if visible.is_empty() {
        visible.push(String::new());
    }
    *DUP_EDIT_PATHS.lock().unwrap() = visible.clone();
    let values: Vec<slint::SharedString> = visible.iter().map(|path| path.as_str().into()).collect();
    ui.set_change_dup_paths(ModelRc::new(VecModel::from(values)));
    ui.set_change_dup_can_start(
        visible.iter().any(|path| !path.trim().is_empty()),
    );
    set_dup_disk_order(ui, &dup_path_disks(&normalize_dup_paths(&visible)));
    ui.set_change_dup_keep_disk_index(0);
}

fn persist_dup_paths(paths: &[String]) -> Result<(), String> {
    let normalized = normalize_dup_paths(paths);
    write_line_list("duplicate_roots.txt", &normalized)
}

fn save_dup_paths(ui: &AppWindow, paths: &[String]) -> Result<(), String> {
    persist_dup_paths(paths)?;
    set_dup_path_models(ui, paths);
    Ok(())
}

fn load_dup_int(name: &str, default: i32) -> i32 {
    fs::read_to_string(duplicate_config_path(name))
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .unwrap_or(default)
}

fn save_dup_int(name: &str, value: i32) -> Result<(), String> {
    fs::write(duplicate_config_path(name), value.to_string())
        .map_err(|error| format!("保存重复分析配置失败：{error}"))
}

fn set_dup_disk_order(ui: &AppWindow, order: &[String]) {
    let values: Vec<slint::SharedString> = order.iter().map(|disk| disk.as_str().into()).collect();
    ui.set_change_dup_disk_order(ModelRc::new(VecModel::from(values)));
}

fn init_duplicate_page(ui: &AppWindow) {
    let paths = load_dup_paths();
    set_dup_path_models(ui, &paths);
    ui.set_change_dup_include_subdirs(true);
    ui.set_change_dup_same_mtime(false);
    ui.set_change_dup_keep_rule(load_dup_int("duplicate_same_disk_rule.txt", 0));
    ui.set_change_dup_sort_mode(load_dup_int("duplicate_sort_mode.txt", 0));
    ui.set_change_dup_folder_sort(load_dup_int("duplicate_folder_sort.txt", 0));
    ui.set_change_dup_view_mode(0);
    ui.set_change_dup_folder_merge(true);
    ui.set_change_dup_running(false);
    ui.set_change_dup_has_result(false);
    ui.set_change_dup_progress(0.0);
    ui.set_change_dup_keep_disk_index(0);
    ui.set_change_dup_status(
        if paths.is_empty() {
            "在路径输入框中填写目录，点击「开始查重」。只按文件名与大小等元数据判定，不读取内容。".to_string()
        } else {
            format!("已保存 {} 个查重路径，点击「开始查重」。", paths.len())
        }
        .into(),
    );
    set_dup_disk_order(ui, &dup_path_disks(&paths));
}

fn format_time_gap(seconds: i64) -> String {
    if seconds <= 2 {
        return String::new();
    }
    let days = seconds / 86_400;
    if days > 0 {
        format!("时间差 {days} 天")
    } else {
        let hours = seconds / 3_600;
        if hours > 0 {
            format!("时间差 {hours} 小时")
        } else {
            format!("时间差 {} 分钟", (seconds / 60).max(1))
        }
    }
}

fn duplicate_rows(state: &DupState) -> Vec<DuplicateRow> {
    let data: Vec<DupRowData> = state.build_rows(state.view, None, false);
    data.into_iter()
        .map(|row| {
            let kind = row.level;
            let folder = if kind == 2 {
                Path::new(&row.path)
                    .parent()
                    .map(|path| path.to_string_lossy().to_string())
                    .unwrap_or_default()
            } else {
                row.subtitle.clone()
            };
            let badge = if kind == 1 {
                let group = &state.groups[row.group_id.max(0) as usize];
                format_time_gap(group.mtime_gap())
            } else {
                String::new()
            };
            let status = if kind == 2 {
                if row.keep {
                    "保留".to_string()
                } else if row.checked {
                    "已选".to_string()
                } else {
                    String::new()
                }
            } else {
                row.status
            };
            DuplicateRow {
                kind,
                checked: row.checked,
                partial: row.partial,
                title: row.title.into(),
                folder: folder.into(),
                path: row.path.into(),
                size: row.size.into(),
                mtime: row.mtime.into(),
                status: status.into(),
                badge: badge.into(),
                group_index: row.group_id,
                file_index: row.file_index,
            }
        })
        .collect()
}

fn duplicate_folder_rows(state: &DupState) -> Vec<DuplicateFolderRow> {
    state
        .build_folder_rows(state.folder_merge, state.folder_sort)
        .into_iter()
        .map(|row: DupFolderData| DuplicateFolderRow {
            header: row.header,
            checked: row.checked,
            partial: row.partial,
            title: row.title.into(),
            path: row.path.into(),
            disk_summary: row.disk_summary.into(),
            count: row.dup_count.to_string().into(),
            groups: row.group_count.to_string().into(),
            selected: row.selected_count.to_string().into(),
            reclaim: changes::format_bytes(row.reclaim).into(),
            latest: short_folder_time(&row.latest).into(),
            badge: if row.time_gap {
                "时间不一致".into()
            } else {
                "".into()
            },
        })
        .collect()
}

fn short_folder_time(value: &str) -> String {
    if value.len() >= 16 && value.as_bytes().get(4) == Some(&b'-') {
        format!("{} {}", &value[5..10], &value[11..16])
    } else {
        value.to_string()
    }
}

fn invalidate_duplicate_result(ui: &AppWindow, message: &str) {
    *DUP_STATE.lock().unwrap() = None;
    DUP_FOLDER_TARGETS.lock().unwrap().clear();
    ui.set_change_dup_has_result(false);
    ui.set_change_dup_keep_disk_index(0);
    set_dup_disk_order(ui, &dup_path_disks(&DUP_EDIT_PATHS.lock().unwrap()));
    ui.set_change_dup_status(message.into());
    refresh_duplicate_view(ui);
}

fn refresh_duplicate_view(ui: &AppWindow) {    let mut guard = DUP_STATE.lock().unwrap();
    let Some(state) = guard.as_mut() else {
        ui.set_change_dup_rows(ModelRc::new(VecModel::from(Vec::<DuplicateRow>::new())));
        ui.set_change_dup_folder_rows(ModelRc::new(VecModel::from(Vec::<DuplicateFolderRow>::new())));
        ui.set_change_dup_selected_count(0);
        ui.set_change_dup_group_count(0);
        ui.set_change_dup_selected_size("0 B".into());
        ui.set_change_dup_reclaimable("0 B".into());
        return;
    };
    state.view = ViewMode::from_index(ui.get_change_dup_view_mode());
    state.sort_mode = SortMode::from_index(ui.get_change_dup_sort_mode());
    state.folder_sort = FolderSort::from_index(ui.get_change_dup_folder_sort());
    state.folder_merge = ui.get_change_dup_folder_merge();

    let rows = duplicate_rows(state);
    let folder_rows = duplicate_folder_rows(state);
    let targets: Vec<Vec<String>> = state
        .build_folder_rows(state.folder_merge, state.folder_sort)
        .into_iter()
        .map(|row| row.paths)
        .collect();
    *DUP_FOLDER_TARGETS.lock().unwrap() = targets;

    ui.set_change_dup_rows(ModelRc::new(VecModel::from(rows)));
    ui.set_change_dup_folder_rows(ModelRc::new(VecModel::from(folder_rows)));
    ui.set_change_dup_selected_count(state.selected_count() as i32);
    ui.set_change_dup_group_count(state.groups.len() as i32);
    ui.set_change_dup_selected_size(changes::format_bytes(state.selected_size()).into());
    ui.set_change_dup_reclaimable(changes::format_bytes(state.stats.reclaimable).into());
    let order: Vec<slint::SharedString> = state
        .disk_order
        .iter()
        .map(|disk| disk.as_str().into())
        .collect();
    let disk_count = order.len() as i32;
    ui.set_change_dup_disk_order(ModelRc::new(VecModel::from(order)));
    if ui.get_change_dup_keep_disk_index() >= disk_count {
        ui.set_change_dup_keep_disk_index(0);
    }
}

fn update_duplicate_path(ui: &AppWindow, index: i32, value: &str) {
    if index < 0 {
        return;
    }
    let mut paths = DUP_EDIT_PATHS.lock().unwrap();
    let Some(slot) = paths.get_mut(index as usize) else {
        return;
    };
    *slot = value.to_string();
    let can_start = paths.iter().any(|path| !path.trim().is_empty());
    let snapshot = paths.clone();
    drop(paths);
    ui.set_change_dup_can_start(can_start);
    let _ = persist_dup_paths(&snapshot);
    if ui.get_change_dup_has_result() {
        invalidate_duplicate_result(ui, "查重范围已更新，请重新开始查重。");
    } else {
        set_dup_disk_order(ui, &dup_path_disks(&normalize_dup_paths(&snapshot)));
        ui.set_change_dup_keep_disk_index(0);
    }
}

fn append_duplicate_path(ui: &AppWindow) {
    let mut paths = DUP_EDIT_PATHS.lock().unwrap().clone();
    paths.push(String::new());
    if let Err(error) = persist_dup_paths(&paths) {
        post_dialog(DialogKind::Error, "保存失败", &error, false, "知道了");
        return;
    }
    set_dup_path_models(ui, &paths);
    ui.set_change_dup_status("已添加一行路径输入框，请填写目录。".into());
}

fn browse_duplicate_path(ui: &AppWindow, index: i32) {
    if index < 0 {
        return;
    }
    let Some(path) = rfd::FileDialog::new()
        .set_title("选择重复文件查重目录")
        .pick_folder()
    else {
        return;
    };
    let value = path.to_string_lossy().to_string();
    let mut paths = DUP_EDIT_PATHS.lock().unwrap();
    if index as usize >= paths.len() {
        return;
    }
    if paths
        .iter()
        .enumerate()
        .any(|(other, item)| other != index as usize && item.eq_ignore_ascii_case(&value))
    {
        drop(paths);
        ui.set_change_dup_status("这个路径已经在查重范围里。".into());
        return;
    }
    paths[index as usize] = value;
    let snapshot = paths.clone();
    drop(paths);
    if let Err(error) = persist_dup_paths(&snapshot) {
        post_dialog(DialogKind::Error, "保存失败", &error, false, "知道了");
        return;
    }
    set_dup_path_models(ui, &snapshot);
    if ui.get_change_dup_has_result() {
        invalidate_duplicate_result(ui, "查重范围已更新，请重新开始查重。");
    }
}

fn remove_duplicate_path(ui: &AppWindow, index: i32) {
    if index < 0 {
        return;
    }
    let mut paths = DUP_EDIT_PATHS.lock().unwrap().clone();
    if index as usize >= paths.len() {
        return;
    }
    let removed = paths.remove(index as usize);
    if let Err(error) = persist_dup_paths(&paths) {
        post_dialog(DialogKind::Error, "保存失败", &error, false, "知道了");
        return;
    }
    set_dup_path_models(ui, &paths);
    if ui.get_change_dup_has_result() && !removed.trim().is_empty() {
        invalidate_duplicate_result(ui, "查重范围已更新，请重新开始查重。");
    } else {
        ui.set_change_dup_status("已移除该查重路径。".into());
    }
}

fn duplicate_scan_options(ui: &AppWindow) -> Result<ScanOptions, String> {
    let raw = DUP_EDIT_PATHS.lock().unwrap().clone();
    let paths = normalize_dup_paths(&raw);
    if paths.is_empty() {
        return Err("请先在路径输入框中填写至少一个查重路径".to_string());
    }
    Ok(ScanOptions {
        roots: paths,
        include_subdirs: ui.get_change_dup_include_subdirs(),
        same_mtime: ui.get_change_dup_same_mtime(),
        keep_rule: KeepRule::from_index(ui.get_change_dup_keep_rule()),
    })
}

fn start_duplicate_scan(ui: &AppWindow) {
    if ui.get_change_dup_running() {
        return;
    }
    let options = match duplicate_scan_options(ui) {
        Ok(options) => options,
        Err(error) => {
            post_dialog(DialogKind::Warning, "查重范围为空", &error, false, "知道了");
            return;
        }
    };
    let paths: Vec<String> = options.roots.clone();
    if let Err(error) = save_dup_paths(ui, &paths) {
        post_dialog(DialogKind::Warning, "查重路径未保存", &error, false, "知道了");
    }
    if let Err(error) = save_dup_int("duplicate_same_disk_rule.txt", ui.get_change_dup_keep_rule()) {
        post_dialog(DialogKind::Warning, "保留规则未保存", &error, false, "知道了");
    }

    let generation = DUP_SCAN_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    DUP_SCAN_CANCEL.store(false, Ordering::SeqCst);
    ui.set_change_dup_running(true);
    ui.set_change_dup_has_result(false);
    ui.set_change_dup_progress(0.0);
    ui.set_change_dup_keep_disk_index(0);
    set_dup_disk_order(ui, &dup_path_disks(&options.roots));
    ui.set_change_dup_rows(ModelRc::new(VecModel::from(Vec::<DuplicateRow>::new())));
    ui.set_change_dup_folder_rows(ModelRc::new(VecModel::from(Vec::<DuplicateFolderRow>::new())));
    ui.set_change_dup_selected_count(0);
    ui.set_change_dup_selected_size("0 B".into());
    ui.set_change_dup_status("正在枚举文件并分组…".into());

    let weak = ui.as_weak();
    let keep_rule = options.keep_rule;
    std::thread::spawn(move || {
        let mut last = Instant::now() - Duration::from_secs(1);
        let progress_weak = weak.clone();
        let mut progress = move |update: ScanProgress| {
            if last.elapsed() < Duration::from_millis(180) {
                return;
            }
            last = Instant::now();
            let weak = progress_weak.clone();
            let ratio = if update.total > 0 {
                update.scanned as f32 / update.total as f32
            } else {
                0.0
            };
            let status = format!(
                "{} · 已扫描 {} 个文件 · 暂存 {} 个重复组",
                update.phase,
                format_thousands(update.scanned),
                format_thousands(update.groups as u64)
            );
            let _ = slint::invoke_from_event_loop(move || {
                if DUP_SCAN_GEN.load(Ordering::SeqCst) != generation {
                    return;
                }
                if let Some(ui) = weak.upgrade() {
                    ui.set_change_dup_progress(ratio);
                    ui.set_change_dup_status(status.into());
                }
            });
        };
        let result = duplicates::scan(&options, &DUP_SCAN_CANCEL, &mut progress);
        let _ = slint::invoke_from_event_loop(move || {
            if DUP_SCAN_GEN.load(Ordering::SeqCst) != generation {
                return;
            }
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_change_dup_running(false);
            if DUP_SCAN_CANCEL.load(Ordering::SeqCst) {
                ui.set_change_dup_status("扫描已停止。".into());
                ui.set_change_dup_progress(0.0);
                if DUP_STATE.lock().unwrap().is_some() {
                    ui.set_change_dup_has_result(true);
                    refresh_duplicate_view(&ui);
                }
                return;
            }
            match result {
                Ok(scan) => {
                    let mut state = DupState::new(scan, keep_rule, Vec::new());
                    state.view = ViewMode::from_index(ui.get_change_dup_view_mode());
                    state.sort_mode = SortMode::from_index(ui.get_change_dup_sort_mode());
                    state.folder_sort = FolderSort::from_index(ui.get_change_dup_folder_sort());
                    state.folder_merge = ui.get_change_dup_folder_merge();
                    let elapsed = state.stats.elapsed_ms;
                    let scanned = state.stats.scanned;
                    let groups = state.groups.len();
                    let fallback = state.stats.fallback_roots;
                    let skipped = state.stats.skipped;
                    *DUP_STATE.lock().unwrap() = Some(state);
                    ui.set_change_dup_has_result(true);
                    ui.set_change_dup_progress(1.0);
                    refresh_duplicate_view(&ui);
                    let mut status = format!(
                        "完成：扫描 {} 个文件，发现 {} 个疑似重复组 · {} ms",
                        format_thousands(scanned),
                        format_thousands(groups as u64),
                        elapsed
                    );
                    if fallback > 0 {
                        status.push_str(&format!(" · {fallback} 个根目录回退到普通遍历"));
                    }
                    if skipped > 0 {
                        status.push_str(&format!(" · 跳过 {skipped} 个不可读项"));
                    }
                    ui.set_change_dup_status(status.into());
                }
                Err(error) => {
                    ui.set_change_dup_status(format!("查重失败：{error}").into());
                    post_dialog(DialogKind::Error, "重复文件扫描失败", &error, false, "知道了");
                }
            }
        });
    });
}

fn clear_duplicate_selection(ui: &AppWindow) {
    let mut guard = DUP_STATE.lock().unwrap();
    if let Some(state) = guard.as_mut() {
        state.clear_all();
        drop(guard);
        refresh_duplicate_view(ui);
    }
}

fn smart_select_duplicates(ui: &AppWindow) {
    let mut guard = DUP_STATE.lock().unwrap();
    if let Some(state) = guard.as_mut() {
        state.smart_select_all();
        drop(guard);
        refresh_duplicate_view(ui);
    }
}

fn select_duplicate_keep_disk(ui: &AppWindow) {
    let disks: Vec<String> = ui
        .get_change_dup_disk_order()
        .iter()
        .map(|disk| disk.to_string())
        .collect();
    let index = ui.get_change_dup_keep_disk_index().max(0) as usize;
    let Some(disk) = disks.get(index).cloned() else {
        ui.set_change_dup_status("还没有可选的磁盘，请先开始查重。".into());
        return;
    };
    let result = {
        let mut guard = DUP_STATE.lock().unwrap();
        guard
            .as_mut()
            .ok_or_else(|| "还没有查重结果".to_string())
            .and_then(|state| state.select_keep_disk(&disk))
    };
    match result {
        Ok((groups, files)) => {
            refresh_duplicate_view(ui);
            ui.set_change_dup_status(
                format!(
                    "已保留 {disk}，涉及 {groups} 个重复组，勾选其他磁盘上的 {files} 个副本。"
                )
                .into(),
            );
        }
        Err(error) => {
            ui.set_change_dup_status(error.into());
        }
    }
}

fn open_duplicate_selected_paths(_ui: &AppWindow) -> Vec<PathBuf> {
    let guard = DUP_STATE.lock().unwrap();
    let Some(state) = guard.as_ref() else {
        return Vec::new();
    };
    state
        .selected_paths()
        .into_iter()
        .map(PathBuf::from)
        .filter(|path| path.exists())
        .collect()
}

fn execute_duplicate_recycle(weak: &slint::Weak<AppWindow>, paths: Vec<PathBuf>) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    let disabled = fsops::recycle_disabled_roots(&paths);
    if !disabled.is_empty() {
        let message = format!(
            "以下磁盘已关闭回收站：{}。继续操作会永久删除文件，已取消。请改用「移动」到指定目录。",
            disabled.join("、")
        );
        ui.set_change_dup_status("该磁盘已关闭回收站，已取消清理".into());
        post_dialog(DialogKind::Error, "已取消清理", &message, false, "知道了");
        return;
    }
    ui.set_change_dup_running(true);
    ui.set_change_dup_status("正在移入回收站…".into());
    let weak = weak.clone();
    std::thread::spawn(move || {
        let result = fsops::recycle_paths(&paths);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return; };
            ui.set_change_dup_running(false);
            match result {
                Ok(count) => {
                    let removed: HashSet<String> = paths
                        .iter()
                        .map(|path| path.to_string_lossy().to_lowercase())
                        .collect();
                    if let Some(state) = DUP_STATE.lock().unwrap().as_mut() {
                        state.remove_paths(&removed);
                    }
                    refresh_duplicate_view(&ui);
                    ui.set_change_dup_status(format!("已移入回收站：{count} 个文件").into());
                    post_dialog(
                        DialogKind::Success,
                        "清理完成",
                        &format!("已将 {count} 个文件移入回收站，可从回收站恢复。"),
                        false,
                        "知道了",
                    );
                }
                Err(error) => {
                    ui.set_change_dup_status(format!("移入回收站失败：{error}").into());
                    post_dialog(DialogKind::Error, "清理失败", &error, false, "知道了");
                }
            }
        });
    });
}

fn execute_duplicate_move(weak: &slint::Weak<AppWindow>, pairs: Vec<(PathBuf, PathBuf)>) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    ui.set_change_dup_running(true);
    ui.set_change_dup_status(format!("正在移动 {} 个文件…", pairs.len()).into());
    let weak = weak.clone();
    std::thread::spawn(move || {
        let mut moved = Vec::new();
        let mut errors = Vec::new();
        for (source, target) in &pairs {
            match fsops::move_duplicate_file(source, target) {
                Ok(_) => moved.push(source.clone()),
                Err(error) => errors.push(format!("{}：{error}", source.display())),
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return; };
            ui.set_change_dup_running(false);
            if !moved.is_empty() {
                let removed: HashSet<String> = moved
                    .iter()
                    .map(|path| path.to_string_lossy().to_lowercase())
                    .collect();
                if let Some(state) = DUP_STATE.lock().unwrap().as_mut() {
                    state.remove_paths(&removed);
                }
                refresh_duplicate_view(&ui);
            }
            let mut message = format!("已移动 {} 个文件", moved.len());
            if !errors.is_empty() {
                message.push_str(&format!("；失败 {} 个", errors.len()));
            }
            ui.set_change_dup_status(message.clone().into());
            let mut body = message;
            if !errors.is_empty() {
                body.push_str("\n\n失败明细（前 20 条）：\n");
                for error in errors.iter().take(20) {
                    body.push_str(error);
                    body.push('\n');
                }
            }
            post_dialog(
                if errors.is_empty() { DialogKind::Success } else { DialogKind::Warning },
                "移动重复文件",
                &body,
                false,
                "知道了",
            );
        });
    });
}

fn load_change_roots() -> Vec<String> {
    let Ok(text) = fs::read_to_string(change_roots_path()) else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for line in text.lines() {
        let value = line.trim();
        if value.is_empty() || roots.iter().any(|item: &String| item.eq_ignore_ascii_case(value)) {
            continue;
        }
        roots.push(value.to_string());
    }
    roots
}

fn set_change_root_options(ui: &AppWindow, roots: &[String]) {
    let options: Vec<slint::SharedString> = roots.iter().map(|item| item.as_str().into()).collect();
    ui.set_change_root_options(ModelRc::new(VecModel::from(options)));
}

fn write_change_roots_file(path: &Path, roots: &[String]) -> Result<(), String> {
    // 首次运行或配置目录被清理时，%APPDATA%\FileToolbox-Rust 可能还不存在；
    // 直接写文件会报 os error 3（系统找不到指定的路径），这里先确保父目录存在。
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("保存搜索范围失败：创建配置目录失败：{error}"))?;
        }
    }
    fs::write(path, roots.join("\n"))
        .map_err(|error| format!("保存搜索范围失败：{error}"))
}

fn save_change_roots(ui: &AppWindow, roots: &[String]) -> Result<(), String> {
    write_change_roots_file(&change_roots_path(), roots)?;
    set_change_root_options(ui, roots);
    Ok(())
}

/// 搜索开始就把范围记入管理列表；已存在时移到最前。
fn remember_change_root(ui: &AppWindow, value: &str) -> Result<(), String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(());
    }
    let mut roots = load_change_roots();
    roots.retain(|item| !item.eq_ignore_ascii_case(value));
    roots.insert(0, value.to_string());
    roots.truncate(100);
    save_change_roots(ui, &roots)
}

fn datetime_value(value: chrono::NaiveDateTime) -> DateTimeValue {
    use chrono::{Datelike, Timelike};
    DateTimeValue {
        year: value.year(),
        month: value.month() as i32,
        day: value.day() as i32,
        hour: value.hour() as i32,
        minute: value.minute() as i32,
    }
}

fn init_change_page(ui: &AppWindow) {
    set_change_root_options(ui, &load_change_roots());
    if let Ok((start, end)) = changes::preset_range(0) {
        ui.set_change_created_start(datetime_value(start));
        ui.set_change_created_end(datetime_value(end));
        ui.set_change_modified_start(datetime_value(start));
        ui.set_change_modified_end(datetime_value(end));
    }
    ui.set_change_created_enabled(true);
    ui.set_change_modified_enabled(false);
    ui.set_change_modified_preset(0);
    ui.set_change_stale_enabled(false);
    ui.set_change_stale_days("30".into());
    ui.set_change_size_enabled(false);
    ui.set_change_include_subdirs(true);
    ui.set_change_group_mode(1);
    ui.set_change_status(
        "默认递归子目录，查今天 00:00 至 23:59 新建的文件；取消勾选可只查当前目录。".into(),
    );
}

fn parse_date_range(
    enabled: bool,
    start: DateTimeValue,
    end: DateTimeValue,
    label: &str,
) -> Result<Option<changes::DateRange>, String> {
    if !enabled {
        return Ok(None);
    }
    let to_naive = |value: DateTimeValue, which: &str| {
        let date = chrono::NaiveDate::from_ymd_opt(value.year, value.month as u32, value.day as u32)
            .ok_or_else(|| format!("{label}{which}日期无效"))?;
        let time = chrono::NaiveTime::from_hms_opt(
            value.hour as u32,
            value.minute as u32,
            0,
        )
        .ok_or_else(|| format!("{label}{which}时间无效"))?;
        Ok::<chrono::NaiveDateTime, String>(date.and_time(time))
    };
    let start = to_naive(start, "开始")?;
    let end = to_naive(end, "结束")?;
    if start > end {
        return Err(format!("{label}开始时间不能晚于结束时间"));
    }
    Ok(Some(changes::DateRange { start, end }))
}

fn parse_size_range(
    enabled: bool,
    min: &str,
    max: &str,
) -> Result<Option<changes::SizeRange>, String> {
    if !enabled {
        return Ok(None);
    }
    let parse = |text: &str, label: &str| -> Result<u64, String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(0);
        }
        text.parse::<u64>()
            .map_err(|_| format!("{label}必须是整数 MB：{text}"))
    };
    let min_mb = parse(min, "最小大小")?;
    let max_mb = parse(max, "最大大小")?;
    if min_mb == 0 && max_mb == 0 {
        return Ok(None);
    }
    if max_mb > 0 && min_mb > max_mb {
        return Err("最小大小不能大于最大大小".to_string());
    }
    Ok(Some(changes::SizeRange { min_mb, max_mb }))
}

fn change_scan_limit(ui: &AppWindow) -> usize {
    match ui.get_change_scan_limit() {
        0 => usize::MAX,
        value if value > 0 => value as usize,
        _ => changes::DEFAULT_LIMIT,
    }
}

fn change_query_from_ui(ui: &AppWindow) -> Result<changes::ChangeQuery, String> {
    let created = parse_date_range(
        ui.get_change_created_enabled(),
        ui.get_change_created_start(),
        ui.get_change_created_end(),
        "创建时间",
    )?;
    let modified = parse_date_range(
        ui.get_change_modified_enabled(),
        ui.get_change_modified_start(),
        ui.get_change_modified_end(),
        "修改时间",
    )?;
    let stale_before = if ui.get_change_stale_enabled() {
        let text = ui.get_change_stale_days();
        let days = text
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("未修改天数必须是整数：{text}"))?;
        if days <= 0 {
            return Err("未修改天数必须大于 0".to_string());
        }
        Some(
            chrono::Local::now().naive_local() - chrono::Duration::days(days),
        )
    } else {
        None
    };
    let size = parse_size_range(
        ui.get_change_size_enabled(),
        ui.get_change_size_min().as_str(),
        ui.get_change_size_max().as_str(),
    )?;

    Ok(changes::ChangeQuery {
        scope: ui.get_change_root().to_string(),
        created,
        modified,
        stale_before,
        size,
        include_subdirs: ui.get_change_include_subdirs(),
        group_mode: changes::GroupMode::from_index(ui.get_change_group_mode()),
        limit: change_scan_limit(ui),
    })
}

fn format_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn apply_change_report(ui: &AppWindow, report: changes::ChangeReport) {
    ui.set_change_query_text(report.query_text.clone().into());
    ui.set_change_has_result(true);

    let folder_rows: Vec<ChangeFolderRow> = report
        .folders
        .iter()
        .take(changes::FOLDER_ROW_LIMIT)
        .enumerate()
        .map(|(index, folder)| ChangeFolderRow {
            rank: (index + 1) as i32,
            folder: folder.folder.clone().into(),
            path: folder.path.clone().into(),
            count: folder.count.to_string().into(),
            size: changes::format_bytes(folder.size).into(),
            share: folder.size_share as f32,
            percent: changes::format_percent(folder.size_share).into(),
        })
        .collect();
    ui.set_change_folder_rows(ModelRc::new(VecModel::from(folder_rows)));

    let scan_limit = ui.get_change_scan_limit();
    let next_limit = if report.truncated {
        if scan_limit == 0 {
            None
        } else if scan_limit <= changes::DEFAULT_LIMIT as i32 {
            Some((changes::EXPANDED_LIMIT as i32, "扩到 30 万"))
        } else if scan_limit <= changes::EXPANDED_LIMIT as i32 {
            Some((0, "扫描全部"))
        } else {
            None
        }
    } else {
        None
    };
    ui.set_change_can_expand(next_limit.is_some());
    ui.set_change_expand_label(next_limit.map(|(_, label)| label).unwrap_or("").into());

    let status = if report.truncated {
        format!(
            "按体积降序 · 已扫描 {} / 共 {} 个文件 · {} · {} ms（已截断）",
            format_thousands(report.scanned),
            format_thousands(report.total),
            changes::format_bytes(report.total_size),
            report.elapsed_ms
        )
    } else if scan_limit == 0 {
        format!(
            "完成（全部）：{} 个文件 · {} · {} ms",
            format_thousands(report.scanned),
            changes::format_bytes(report.total_size),
            report.elapsed_ms
        )
    } else {
        format!(
            "完成：{} 个文件 · {} · {} ms",
            format_thousands(report.scanned),
            changes::format_bytes(report.total_size),
            report.elapsed_ms
        )
    };
    ui.set_change_status(status.into());
}

fn open_change_folder(ui: &AppWindow, index: i32) {
    if index < 0 {
        return;
    }
    let Some(report) = CHANGE_REPORT.lock().unwrap().clone() else {
        return;
    };
    let Some(folder) = report.folders.get(index as usize) else {
        return;
    };
    if folder.path.trim().is_empty() {
        ui.set_change_status("这一行没有可打开的文件夹路径。".into());
        return;
    }
    let path = PathBuf::from(&folder.path);
    if !path.is_dir() {
        ui.set_change_status(format!("文件夹不存在或暂时无法访问：{}", folder.path).into());
        return;
    }
    match open_folder_shell(&path) {
        Ok(()) => ui.set_change_status(format!("已打开文件夹：{}", folder.path).into()),
        Err(error) => {
            ui.set_change_status(format!("打开文件夹失败：{error}").into());
        }
    }
}

fn start_change_query(ui: &AppWindow) {
    if ui.get_change_running() {
        return;
    }
    let query = match change_query_from_ui(ui) {
        Ok(query) => query,
        Err(error) => {
            post_dialog(DialogKind::Error, "参数有误", &error, false, "知道了");
            return;
        }
    };

    ui.set_change_running(true);
    ui.set_change_has_result(false);
    ui.set_change_can_expand(false);
    ui.set_change_expand_label("".into());
    *CHANGE_REPORT.lock().unwrap() = None;
    ui.set_change_status("正在查询 Everything 索引…".into());
    ui.set_change_query_text(query.search_text().into());
    if let Err(error) = remember_change_root(ui, &query.scope) {
        post_dialog(DialogKind::Warning, "搜索范围未保存", &error, false, "知道了");
    }

    let weak = ui.as_weak();
    let generation = CHANGE_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        let result = changes::run_query(&query);
        let _ = slint::invoke_from_event_loop(move || {
            if CHANGE_GEN.load(Ordering::SeqCst) != generation {
                return;
            }
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_change_running(false);
            match result {
                Ok(report) => {
                    apply_change_report(&ui, report.clone());
                    *CHANGE_REPORT.lock().unwrap() = Some(report);
                }
                Err(error) => {
                    ui.set_change_status("分析失败，请检查 Everything 与网络索引".into());
                    post_dialog(DialogKind::Error, "硬盘分析失败", &error, false, "知道了");
                }
            }
        });
    });
}

fn export_change_csv(ui: &AppWindow) {
    let Some(report) = CHANGE_REPORT.lock().unwrap().clone() else {
        post_dialog(
            DialogKind::Warning,
            "暂无可导出的结果",
            "请先完成一次分析。",
            false,
            "知道了",
        );
        return;
    };
    let default_name = if report.start.is_empty() || report.end.is_empty() {
        "硬盘分析-全部.csv".to_string()
    } else {
        format!(
            "硬盘分析-{}-{}.csv",
            report.start.replace('-', ""),
            report.end.replace('-', "")
        )
    };
    let Some(path) = rfd::FileDialog::new()
        .set_title("导出硬盘分析明细")
        .set_file_name(&default_name)
        .add_filter("CSV 文件", &["csv"])
        .save_file()
    else {
        return;
    };
    ui.set_change_status("正在导出 CSV…".into());
    let weak = ui.as_weak();
    // 30 万条明细的 CSV 写入可能持续数秒，不能占着 UI 线程。
    std::thread::spawn(move || {
        let result = report.write_csv(&path);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return; };
            match result {
                Ok(()) => {
                    ui.set_change_status(format!("已导出：{}", path.display()).into());
                    post_dialog(
                        DialogKind::Success,
                        "导出完成",
                        &format!("已写入：\n{}", path.display()),
                        false,
                        "知道了",
                    );
                }
                Err(error) => {
                    ui.set_change_status(format!("导出失败：{error}").into());
                    post_dialog(DialogKind::Error, "导出失败", &error, false, "知道了");
                }
            }
        });
    });
}

fn main() -> Result<(), slint::PlatformError> {
    // 差分测试入口：--cli 时不初始化窗口，直接跑工具函数。
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.iter().any(|arg| arg == "--changes-probe") {
        if let Err(error) = changes::run_probe() {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if cli::has_flag(&argv) {
        std::process::exit(cli::run(&argv));
    }
    // 默认用软件渲染：远程桌面 / 虚拟机 / 老显卡上 femtovg 可能直接白屏。
    // 需要 GPU 渲染时显式设置 SLINT_BACKEND=winit-femtovg 覆盖即可。
    if std::env::var_os("SLINT_BACKEND").is_none() {
        // SAFETY: 启动早期、其他线程尚未读取环境变量。
        unsafe {
            std::env::set_var("SLINT_BACKEND", "winit-software");
        }
    }
    // 4K 屏 + 系统未缩放时自动放大，避免界面在高分屏上显得过小。
    #[cfg(windows)]
    auto_scale_for_4k();
    let ui = AppWindow::new()?;
    *ui_slot().lock().unwrap() = Some(ui.as_weak());
    {
        let state = image_options().lock().unwrap().clone();
        apply_image_options(&ui, &state);
    }
    {
        let bridge = ui.global::<PathDropBridge>();
        bridge.on_register(|page, field, x, y, width, height| {
            let mut fields = path_drop_fields().lock().unwrap();
            fields.retain(|entry| entry.page != page || entry.field != field);
            fields.push(PathDropField {
                page,
                field,
                x,
                y,
                width,
                height,
            });
        });
    }
    ui.set_ffmpeg_ready(ffmpeg_ready());
    start_encoder_detect(&ui.as_weak());
    if let Some(page) = std::env::args().find_map(|arg| arg.strip_prefix("--page=").and_then(|v| v.parse::<i32>().ok())) {
        ui.set_current_page(page.clamp(0, 22));
        ui.set_tool_log_expanded(false);
    }
    setup_favorites(&ui);
    init_change_page(&ui);
    init_duplicate_page(&ui);
    {
        let weak = ui.as_weak();
        ui.on_change_browse_root({
            let weak = weak.clone();
            move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                if ui.get_change_running() {
                    return;
                }
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("选择要分析的目录（本机或已映射的网络盘）")
                    .pick_folder()
                {
                    ui.set_change_root(path.to_string_lossy().to_string().into());
                }
            }
        });
        ui.on_change_paste_root({
            let weak = weak.clone();
            move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                if let Some(path) = clipboard_source() {
                    ui.set_change_root(path.to_string_lossy().to_string().into());
                }
            }
        });
        ui.on_change_created_preset_changed({
            let weak = weak.clone();
            move |index| {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                if let Ok((start, end)) = changes::preset_range(index) {
                    ui.set_change_created_start(datetime_value(start));
                    ui.set_change_created_end(datetime_value(end));
                }
            }
        });
        ui.on_change_modified_preset_changed({
            let weak = weak.clone();
            move |index| {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                if let Ok((start, end)) = changes::preset_range(index) {
                    ui.set_change_modified_start(datetime_value(start));
                    ui.set_change_modified_end(datetime_value(end));
                }
            }
        });
        ui.on_change_open_root_dialog({
            let weak = weak.clone();
            move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                set_change_root_options(&ui, &load_change_roots());
                ui.set_change_root_dialog_open(true);
            }
        });
        ui.on_change_close_root_dialog({
            let weak = weak.clone();
            move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_change_root_dialog_open(false);
                }
            }
        });
        ui.on_change_add_root_current({
            let weak = weak.clone();
            move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let value = ui.get_change_root().to_string();
                if value.trim().is_empty() {
                    post_dialog(
                        DialogKind::Warning,
                        "搜索范围为空",
                        "请先在搜索范围里填写路径或 Everything 语法。",
                        false,
                        "知道了",
                    );
                    return;
                }
                if let Err(error) = remember_change_root(&ui, &value) {
                    post_dialog(DialogKind::Error, "保存失败", &error, false, "知道了");
                }
            }
        });
        ui.on_change_browse_add_root({
            let weak = weak.clone();
            move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let Some(path) = rfd::FileDialog::new()
                    .set_title("添加搜索范围")
                    .pick_folder()
                else {
                    return;
                };
                let value = path.to_string_lossy().to_string();
                if let Err(error) = remember_change_root(&ui, &value) {
                    post_dialog(DialogKind::Error, "保存失败", &error, false, "知道了");
                    return;
                }
                ui.set_change_root(value.into());
            }
        });
        ui.on_change_remove_root({
            let weak = weak.clone();
            move |index| {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let mut roots = load_change_roots();
                if index < 0 || index as usize >= roots.len() {
                    return;
                }
                roots.remove(index as usize);
                if let Err(error) = save_change_roots(&ui, &roots) {
                    post_dialog(DialogKind::Error, "保存失败", &error, false, "知道了");
                }
            }
        });
        ui.on_change_set_root_current({
            let weak = weak.clone();
            move |index| {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let roots = load_change_roots();
                if index < 0 || index as usize >= roots.len() {
                    return;
                }
                ui.set_change_root(roots[index as usize].clone().into());
                ui.set_change_root_dialog_open(false);
            }
        });
        ui.on_change_clear_roots({
            let weak = weak.clone();
            move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                if let Err(error) = save_change_roots(&ui, &[]) {
                    post_dialog(DialogKind::Error, "保存失败", &error, false, "知道了");
                }
            }
        });
        ui.on_change_group_mode_changed({
            let weak = weak.clone();
            move |index| {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                ui.set_change_group_mode(index);
                if ui.get_change_has_result() && !ui.get_change_running() {
                    start_change_query(&ui);
                }
            }
        });
        ui.on_change_analyze({
            let weak = weak.clone();
            move || {
                if let Some(ui) = weak.upgrade() {
                    start_change_query(&ui);
                }
            }
        });
        ui.on_change_expand_limit({
            let weak = weak.clone();
            move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let current = ui.get_change_scan_limit();
                let next = if current == 0 {
                    return;
                } else if current <= changes::DEFAULT_LIMIT as i32 {
                    changes::EXPANDED_LIMIT as i32
                } else if current <= changes::EXPANDED_LIMIT as i32 {
                    0
                } else {
                    return;
                };
                ui.set_change_scan_limit(next);
                start_change_query(&ui);
            }
        });
        ui.on_change_export_csv({
            let weak = weak.clone();
            move || {
                if let Some(ui) = weak.upgrade() {
                    export_change_csv(&ui);
                }
            }
        });
        ui.on_change_open_folder({
            let weak = weak.clone();
            move |index| {
                if let Some(ui) = weak.upgrade() {
                    open_change_folder(&ui, index);
                }
            }
        });

        ui.on_change_dup_path_changed({
            let weak = weak.clone();
            move |index, value| {
                if let Some(ui) = weak.upgrade() {
                    update_duplicate_path(&ui, index, value.as_str());
                }
            }
        });
        ui.on_change_dup_add_path({
            let weak = weak.clone();
            move || {
                if let Some(ui) = weak.upgrade() {
                    append_duplicate_path(&ui);
                }
            }
        });
        ui.on_change_dup_browse_path({
            let weak = weak.clone();
            move |index| {
                if let Some(ui) = weak.upgrade() {
                    browse_duplicate_path(&ui, index);
                }
            }
        });
        ui.on_change_dup_remove_path({
            let weak = weak.clone();
            move |index| {
                if let Some(ui) = weak.upgrade() {
                    remove_duplicate_path(&ui, index);
                }
            }
        });
        ui.on_change_dup_select_keep_disk({
            let weak = weak.clone();
            move || {
                if let Some(ui) = weak.upgrade() {
                    select_duplicate_keep_disk(&ui);
                }
            }
        });
        ui.on_change_dup_start({
            let weak = weak.clone();
            move || {
                if let Some(ui) = weak.upgrade() {
                    start_duplicate_scan(&ui);
                }
            }
        });
        ui.on_change_dup_stop({
            let weak = weak.clone();
            move || {
                let Some(ui) = weak.upgrade() else { return; };
                DUP_SCAN_CANCEL.store(true, Ordering::SeqCst);
                DUP_SCAN_GEN.fetch_add(1, Ordering::SeqCst);
                ui.set_change_dup_running(false);
                ui.set_change_dup_progress(0.0);
                ui.set_change_dup_status("扫描已停止。".into());
            }
        });
        ui.on_change_dup_smart_select({
            let weak = weak.clone();
            move || {
                if let Some(ui) = weak.upgrade() {
                    smart_select_duplicates(&ui);
                }
            }
        });
        ui.on_change_dup_clear_selection({
            let weak = weak.clone();
            move || {
                if let Some(ui) = weak.upgrade() {
                    clear_duplicate_selection(&ui);
                }
            }
        });
        ui.on_change_dup_toggle_file({
            let weak = weak.clone();
            move |group, file, checked| {
                let Some(ui) = weak.upgrade() else { return; };
                let result = {
                    let mut guard = DUP_STATE.lock().unwrap();
                    guard
                        .as_mut()
                        .ok_or_else(|| "还没有查重结果".to_string())
                        .and_then(|state| state.toggle_file(group as usize, file as usize, checked))
                };
                match result {
                    Ok(()) => refresh_duplicate_view(&ui),
                    Err(error) => {
                        ui.set_change_dup_status(error.into());
                        refresh_duplicate_view(&ui);
                    }
                }
            }
        });
        ui.on_change_dup_toggle_group({
            let weak = weak.clone();
            move |group, checked| {
                let Some(ui) = weak.upgrade() else { return; };
                let result = {
                    let mut guard = DUP_STATE.lock().unwrap();
                    guard
                        .as_mut()
                        .ok_or_else(|| "还没有查重结果".to_string())
                        .and_then(|state| state.set_group_selected(group as usize, checked))
                };
                match result {
                    Ok(()) => refresh_duplicate_view(&ui),
                    Err(error) => ui.set_change_dup_status(error.into()),
                }
            }
        });
        ui.on_change_dup_toggle_folder({
            let weak = weak.clone();
            move |index, checked| {
                let Some(ui) = weak.upgrade() else { return; };
                let paths = DUP_FOLDER_TARGETS
                    .lock()
                    .unwrap()
                    .get(index as usize)
                    .cloned()
                    .unwrap_or_default();
                if paths.is_empty() {
                    return;
                }
                let result = {
                    let mut guard = DUP_STATE.lock().unwrap();
                    guard
                        .as_mut()
                        .ok_or_else(|| "还没有查重结果".to_string())
                        .and_then(|state| state.set_paths_selected(&paths, checked))
                };
                match result {
                    Ok(_) => refresh_duplicate_view(&ui),
                    Err(error) => ui.set_change_dup_status(error.into()),
                }
            }
        });
        ui.on_change_dup_request_recycle({
            let weak = weak.clone();
            move || {
                let Some(ui) = weak.upgrade() else { return; };
                let paths = open_duplicate_selected_paths(&ui);
                if paths.is_empty() {
                    post_dialog(
                        DialogKind::Warning,
                        "没有可清理的文件",
                        "请先勾选要清理的重复文件。",
                        false,
                        "知道了",
                    );
                    return;
                }
                let size = {
                    let guard = DUP_STATE.lock().unwrap();
                    guard.as_ref().map(|state| state.selected_size()).unwrap_or(0)
                };
                let disabled = fsops::recycle_disabled_roots(&paths);
                if !disabled.is_empty() {
                    let message = format!(
                        "以下磁盘已关闭回收站：{}。继续操作会永久删除文件，已取消。请改用「移动」到指定目录。",
                        disabled.join("、")
                    );
                    ui.set_change_dup_status("该磁盘已关闭回收站，已取消清理".into());
                    post_dialog(DialogKind::Error, "已取消清理", &message, false, "知道了");
                    return;
                }
                let message = format!(
                    "将把 {} 个文件移入回收站，可释放 {}。\n\n仅按文件元数据匹配，未校验内容；确认继续？",
                    paths.len(),
                    changes::format_bytes(size)
                );
                request_confirm(&message, PendingAction::DupRecycle(paths));
            }
        });
        ui.on_change_dup_request_move({
            let weak = weak.clone();
            move || {
                let Some(ui) = weak.upgrade() else { return; };
                let target = ui.get_change_dup_target().trim().to_string();
                if target.is_empty() {
                    post_dialog(
                        DialogKind::Warning,
                        "移动目标为空",
                        "请先选择或填写移动目标目录。",
                        false,
                        "知道了",
                    );
                    return;
                }
                let mut pairs = Vec::new();
                {
                    let guard = DUP_STATE.lock().unwrap();
                    let Some(state) = guard.as_ref() else {
                        return;
                    };
                    for (group_index, group) in state.groups.iter().enumerate() {
                        for (file_index, file) in group.files.iter().enumerate() {
                            if !state.selected[group_index][file_index] {
                                continue;
                            }
                            pairs.push((
                                PathBuf::from(&file.path),
                                duplicates::move_target(Path::new(&target), file),
                            ));
                        }
                    }
                }
                if pairs.is_empty() {
                    post_dialog(
                        DialogKind::Warning,
                        "没有可移动的文件",
                        "请先勾选要移动的重复文件。",
                        false,
                        "知道了",
                    );
                    return;
                }
                let message = format!(
                    "将把 {} 个文件移动到：\n{}\n\n目标已存在时自动加 _1 后缀，不覆盖原文件；仅按文件元数据匹配，未校验内容。确认继续？",
                    pairs.len(),
                    target
                );
                request_confirm(&message, PendingAction::DupMove(pairs));
            }
        });
        ui.on_change_dup_browse_target({
            let weak = weak.clone();
            move || {
                let Some(ui) = weak.upgrade() else { return; };
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("选择重复文件移动目标")
                    .pick_folder()
                {
                    ui.set_change_dup_target(path.to_string_lossy().to_string().into());
                }
            }
        });
        ui.on_change_dup_open_folder({
            let weak = weak.clone();
            move |path| {
                let Some(ui) = weak.upgrade() else { return; };
                let path = PathBuf::from(path.as_str());
                let folder = if path.is_dir() {
                    path
                } else {
                    path.parent().map(Path::to_path_buf).unwrap_or(path)
                };
                match open_folder_shell(&folder) {
                    Ok(()) => ui.set_change_dup_status(format!("已打开：{}", folder.display()).into()),
                    Err(error) => ui.set_change_dup_status(format!("打开失败：{error}").into()),
                }
            }
        });
        ui.on_change_dup_reveal_file({
            let weak = weak.clone();
            move |path| {
                let Some(_ui) = weak.upgrade() else { return; };
                reveal_path_in_explorer(Path::new(path.as_str()));
            }
        });
        ui.on_change_dup_view_changed({
            let weak = weak.clone();
            move |index| {
                let Some(ui) = weak.upgrade() else { return; };
                ui.set_change_dup_view_mode(index);
                refresh_duplicate_view(&ui);
            }
        });
        ui.on_change_dup_sort_changed({
            let weak = weak.clone();
            move |index| {
                let Some(ui) = weak.upgrade() else { return; };
                ui.set_change_dup_sort_mode(index);
                if let Err(error) = save_dup_int("duplicate_sort_mode.txt", index) {
                    post_dialog(DialogKind::Warning, "保存失败", &error, false, "知道了");
                }
                refresh_duplicate_view(&ui);
            }
        });
        ui.on_change_dup_folder_sort_changed({
            let weak = weak.clone();
            move |index| {
                let Some(ui) = weak.upgrade() else { return; };
                ui.set_change_dup_folder_sort(index);
                if let Err(error) = save_dup_int("duplicate_folder_sort.txt", index) {
                    post_dialog(DialogKind::Warning, "保存失败", &error, false, "知道了");
                }
                refresh_duplicate_view(&ui);
            }
        });
        ui.on_change_dup_keep_rule_changed({
            let weak = weak.clone();
            move |index| {
                let Some(ui) = weak.upgrade() else { return; };
                ui.set_change_dup_keep_rule(index);
                if let Err(error) = save_dup_int("duplicate_same_disk_rule.txt", index) {
                    post_dialog(DialogKind::Warning, "保存失败", &error, false, "知道了");
                }
                if let Some(state) = DUP_STATE.lock().unwrap().as_mut() {
                    state.set_keep_rule(KeepRule::from_index(index));
                }
                refresh_duplicate_view(&ui);
            }
        });
        ui.on_change_dup_folder_merge_changed({
            let weak = weak.clone();
            move |checked| {
                let Some(ui) = weak.upgrade() else { return; };
                ui.set_change_dup_folder_merge(checked);
                refresh_duplicate_view(&ui);
            }
        });
        ui.on_change_dup_include_subdirs_changed({
            let weak = weak.clone();
            move |checked| {
                let Some(ui) = weak.upgrade() else { return; };
                ui.set_change_dup_include_subdirs(checked);
                if ui.get_change_dup_has_result() {
                    invalidate_duplicate_result(&ui, "查重条件已更新，请重新开始查重。");
                }
            }
        });
        ui.on_change_dup_same_mtime_changed({
            let weak = weak.clone();
            move |checked| {
                let Some(ui) = weak.upgrade() else { return; };
                ui.set_change_dup_same_mtime(checked);
                if ui.get_change_dup_has_result() {
                    invalidate_duplicate_result(&ui, "查重条件已更新，请重新开始查重。");
                }
            }
        });
    }
    restore_window_state(&ui);
    restore_hash_column_widths(&ui);
    // 资源管理器拖入文件：Slint 1.19 后端不转发 OS DroppedFile，
    // 用官方 WinitWindowAccessor 在 winit 事件层拦截（见官方 issue #1967）。
    #[cfg(target_os = "windows")]
    {
        let drop_weak = ui.as_weak();
        ui.window().on_winit_window_event(move |win, event| {
            let WindowEvent::DroppedFile(path) = event else {
                return slint::winit_030::EventResult::Propagate;
            };
            let Some(ui) = drop_weak.upgrade() else {
                return slint::winit_030::EventResult::PreventDefault;
            };
            let position = win
                .with_winit_window(|window| window.inner_position().ok())
                .flatten()
                .and_then(|inner| {
                    cursor_screen_position()
                        .map(|(x, y)| ((x - inner.x) as f64, (y - inner.y) as f64))
                })
                .map(|(px, py)| {
                    let scale = ui.window().scale_factor() as f64;
                    ((px / scale) as f32, (py / scale) as f32)
                });
            handle_dropped_path(&ui, path.clone(), position);
            slint::winit_030::EventResult::PreventDefault
        });
    }
    {
        let close_weak = ui.as_weak();
        ui.window().on_close_requested(move || {
            if let Some(ui) = close_weak.upgrade() {
                save_window_state(current_window_state(&ui));
                save_hash_column_widths(&ui);
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    let weak = ui.as_weak();

    ui.on_group_browse({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_group_running() {
                return;
            }
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择源目录")
                .pick_folder()
            {
                select_source(&ui, &path);
            }
        }
    });

    ui.on_group_paste({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_group_running() {
                return;
            }
            match clipboard_source() {
                Some(path) => select_source(&ui, &path),
                None => {}
            }
        }
    });

    ui.on_group_start({
        let weak = weak.clone();
        move || {
            start_grouping(&weak);
        }
    });

    ui.on_group_suffix_changed({
        let weak = weak.clone();
        move |value| {
            if let Some(ui) = weak.upgrade() {
                if ui.get_group_mode() == 0 {
                    ui.set_group_prefix(grouping::prefix_from_suffix(&value).into());
                }
            }
        }
    });

    ui.on_group_set_suffix({
        let weak = weak.clone();
        move |value| {
            let Some(ui) = weak.upgrade() else { return; };
            let text = value.to_string();
            if ui.get_group_mode() == 0 {
                ui.set_group_suffix_count(value);
                ui.set_group_prefix(grouping::prefix_from_suffix(&text).into());
            } else {
                ui.set_group_suffix_ym(value);
            }
        }
    });

    ui.on_group_mode_changed({
        let weak = weak.clone();
        move |index| {
            if let Some(ui) = weak.upgrade() {
                if index == 0 {
                    ui.set_group_prefix(
                        grouping::prefix_from_suffix(&ui.get_group_suffix_count()).into(),
                    );
                }
            }
        }
    });

    let rename_plan: Arc<Mutex<Option<rename::Plan>>> = Arc::new(Mutex::new(None));

    ui.on_rename_browse({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_rename_running() {
                return;
            }
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择文件夹")
                .pick_folder()
            {
                select_rename_source(&ui, &path);
            }
        }
    });

    ui.on_rename_paste({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_rename_running() {
                return;
            }
            match clipboard_source() {
                Some(path) => select_rename_source(&ui, &path),
                None => {}
            }
        }
    });

    ui.on_rename_preview({
        let weak = weak.clone();
        let rename_plan = rename_plan.clone();
        move || {
            if weak.upgrade().is_some() {
                preview_rename(&weak, &rename_plan);
            }
        }
    });

    ui.on_rename_execute({
        let weak = weak.clone();
        let rename_plan = rename_plan.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                request_rename_execution(&ui, &rename_plan);
            }
        }
    });

    ui.on_rename_clear({
        let weak = weak.clone();
        let rename_plan = rename_plan.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_rename_running() {
                    return;
                }
                *rename_plan.lock().unwrap() = None;
                ui.set_rename_rows(ModelRc::new(VecModel::from(Vec::<RenameRow>::new())));
                ui.set_rename_old_width(0.0);
                ui.set_rename_new_width(0.0);
                ui.set_rename_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
                ui.set_rename_log_expanded(false);
                ui.set_rename_status("已清空预览。先预览，确认无误后再执行。".into());
            }
        }
    });

    ui.on_rename_log_clear({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_rename_logs(empty_logs());
            }
        }
    });

    ui.on_rename_log_copy({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                let text = ui
                    .get_rename_logs()
                    .iter()
                    .map(|line| format!("{}  {}", line.time, line.message))
                    .collect::<Vec<_>>()
                    .join("\r\n");
                let _ = clipboard_win::set_clipboard_string(&text);
            }
        }
    });

    ui.on_flatten_browse({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_flatten_running() {
                return;
            }
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择根目录")
                .pick_folder()
            {
                ui.set_flatten_source(path.to_string_lossy().to_string().into());
                ui.set_flatten_status("已选择根目录，点击“开始移动”。".into());
            }
        }
    });

    ui.on_flatten_paste({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_flatten_running() {
                return;
            }
            match clipboard_source() {
                Some(path) => {
                    ui.set_flatten_source(path.to_string_lossy().to_string().into());
                    ui.set_flatten_status("已选择根目录，点击“开始移动”。".into());
                }
                None => {}
            }
        }
    });

    ui.on_flatten_start({
        let weak = weak.clone();
        move || start_flatten(&weak)
    });

    ui.on_empty_browse({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_empty_running() {
                return;
            }
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择目标目录")
                .pick_folder()
            {
                ui.set_empty_source(path.to_string_lossy().to_string().into());
                ui.set_empty_status("已选择目标目录，点击“开始清理”。".into());
            }
        }
    });

    ui.on_empty_paste({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_empty_running() {
                return;
            }
            match clipboard_source() {
                Some(path) => {
                    ui.set_empty_source(path.to_string_lossy().to_string().into());
                    ui.set_empty_status("已选择目标目录，点击“开始清理”。".into());
                }
                None => {}
            }
        }
    });

    ui.on_empty_start({
        let weak = weak.clone();
        move || start_empty(&weak)
    });

    ui.on_tool_browse_source({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_tool_running() {
                return;
            }
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择源目录")
                .pick_folder()
            {
                ui.set_tool_source(path.to_string_lossy().to_string().into());
                ui.set_tool_status("已选择源目录，设置参数后点击开始。".into());
            }
        }
    });

    ui.on_tool_browse_output({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_tool_running() {
                return;
            }
            let page = ui.get_current_page();
            let is_file = matches!(page, 8 | 14 | 16 | 20);
            let chosen = if is_file {
                rfd::FileDialog::new().set_title("选择输出文件").save_file()
            } else {
                rfd::FileDialog::new().set_title("选择输出目录").pick_folder()
            };
            if let Some(path) = chosen {
                ui.set_tool_output(path.to_string_lossy().to_string().into());
                ui.set_tool_status("已选择输出路径，设置参数后点击开始。".into());
            }
        }
    });

    ui.on_tool_paste_source({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_tool_running() {
                return;
            }
            match clipboard_source() {
                Some(path) => {
                    ui.set_tool_source(path.to_string_lossy().to_string().into());
                    ui.set_tool_status("已粘贴源路径，设置参数后点击开始。".into());
                }
                None => {}
            }
        }
    });

    ui.on_tool_paste_output({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_tool_running() {
                return;
            }
            match clipboard_source() {
                Some(path) => {
                    ui.set_tool_output(path.to_string_lossy().to_string().into());
                    ui.set_tool_status("已粘贴输出路径，设置参数后点击开始。".into());
                }
                None => {}
            }
        }
    });

    // ===== ⑩ 音轨提取：常用提取目录管理与预约 =====

    ui.on_ae_open_dirs({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_tool_running() {
                return;
            }
            let snapshot = ae_config().lock().unwrap().dirs.clone();
            refresh_ae_dirs(&ui, &snapshot);
            ui.set_ae_dirs_message("".into());
            ui.set_ae_dirs_message_kind(0);
            ui.set_ae_dirs_open(true);
        }
    });

    ui.on_ae_close_dirs({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_ae_dirs_open(false);
            ui.set_ae_dirs_message("".into());
            ui.set_ae_dirs_message_kind(0);
            ui.set_ae_dir_input("".into());
        }
    });

    ui.on_ae_add_dir({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let raw = ui.get_ae_dir_input().to_string();
            add_audio_dir_entry(&ui, &raw);
        }
    });

    ui.on_ae_browse_dir({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_tool_running() {
                return;
            }
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择要加入常用列表的目录")
                .pick_folder()
            {
                add_audio_dir_entry(&ui, &path.to_string_lossy());
            }
        }
    });

    ui.on_ae_remove_dir({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_tool_running() {
                return;
            }
            let mut removed: Option<String> = None;
            let snapshot;
            {
                let mut config = ae_config().lock().unwrap();
                let idx = index.max(0) as usize;
                if idx < config.dirs.len() {
                    removed = Some(config.dirs.remove(idx).path);
                    let _ = save_audio_config(&config);
                }
                snapshot = config.dirs.clone();
            }
            refresh_ae_dirs(&ui, &snapshot);
            if let Some(path) = removed {
                ui.set_tool_status(format!("已移除常用提取目录：{path}").into());
                ui.set_ae_dirs_message(format!("已移除：{path}").into());
                ui.set_ae_dirs_message_kind(0);
            }
        }
    });

    ui.on_ae_dir_flag({
        let weak = weak.clone();
        move |index, which, value| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_tool_running() {
                // 运行期间不允许改：恢复显示，避免勾选框状态与配置不一致。
                let snapshot = ae_config().lock().unwrap().dirs.clone();
                refresh_ae_dirs(&ui, &snapshot);
                return;
            }
            let snapshot;
            {
                let mut config = ae_config().lock().unwrap();
                let idx = index.max(0) as usize;
                if let Some(entry) = config.dirs.get_mut(idx) {
                    match which {
                        0 => entry.recursive = value,
                        1 => entry.keep_structure = value,
                        2 => entry.skip_existing = value,
                        3 => entry.move_to_tts = value,
                        _ => {}
                    }
                    let _ = save_audio_config(&config);
                }
                snapshot = config.dirs.clone();
            }
            refresh_ae_dirs(&ui, &snapshot);
            ui.set_ae_dirs_message("".into());
            ui.set_ae_dirs_message_kind(0);
        }
    });

    ui.on_ae_start_dirs({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_tool_running() {
                return;
            }
            let entries = ae_config().lock().unwrap().dirs.clone();
            start_audio_batch(&weak, entries, "一键提取", true);
        }
    });

    ui.on_ae_apply_schedule({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_tool_running() {
                return;
            }
            let enabled = ui.get_ae_schedule_on();
            let daily = ui.get_ae_schedule_mode() == 1;
            let raw_time = ui.get_ae_schedule_time().to_string();
            if enabled {
                let Some((hour, minute)) = parse_hhmm(&raw_time) else {
                    ui.set_tool_status(
                        "预约时间格式不对，请填写 HH:MM（例如 01:00）。".into(),
                    );
                    let snapshot = ae_config().lock().unwrap().schedule.clone();
                    refresh_ae_schedule_ui(&ui, &snapshot);
                    return;
                };
                let time = normalize_hhmm(hour, minute);
                let next = next_fire_ts(chrono::Local::now(), hour, minute);
                let schedule = AudioScheduleState {
                    enabled: true,
                    time,
                    daily,
                    next_fire: Some(next),
                };
                {
                    let mut config = ae_config().lock().unwrap();
                    config.schedule = schedule.clone();
                }
                refresh_ae_schedule_ui(&ui, &schedule);
                let status = audio_schedule_status_text(&schedule);
                ui.set_tool_status(format!("预约已生效（仅当前窗口）：{status}").into());
                push_tool_log(&weak, format!("预约提取已设置（仅当前窗口有效）：{status}"), 0);
            } else {
                let time = parse_hhmm(&raw_time)
                    .map(|(hour, minute)| normalize_hhmm(hour, minute))
                    .unwrap_or_else(|| "01:00".into());
                let schedule = AudioScheduleState {
                    enabled: false,
                    time,
                    daily,
                    next_fire: None,
                };
                {
                    let mut config = ae_config().lock().unwrap();
                    config.schedule = schedule.clone();
                }
                refresh_ae_schedule_ui(&ui, &schedule);
                ui.set_tool_status("已取消预约提取。".into());
                push_tool_log(&weak, "已取消预约提取。", 0);
            }
        }
    });

    ui.on_tool_start({
        let weak = weak.clone();
        move || start_tool(&weak)
    });

    ui.on_tool_files_dropped({
        let weak = weak.clone();
        move |paths| {
            let list: Vec<PathBuf> = paths.iter().map(|path| PathBuf::from(path.to_string())).collect();
            let page = weak.upgrade().map(|ui| ui.get_current_page()).unwrap_or_default();
            if page == 13 {
                add_image_paths(&weak, list);
            } else {
                add_video_paths(&weak, list);
            }
        }
    });

    ui.on_tool_dropped_files({
        move |data| {
            let mut out: Vec<slint::SharedString> = Vec::new();
            if data.has_file_paths() {
                if let Ok(paths) = data.file_paths() {
                    for path in paths {
                        out.push(path.to_string_lossy().to_string().into());
                    }
                }
            }
            ModelRc::new(VecModel::from(out))
        }
    });

    ui.on_tool_video_remove({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            let running = ui.get_tool_running();
            let path = {
                let items = video_items().lock().unwrap();
                let index = index.max(0) as usize;
                let Some(path) = items.get(index).cloned() else { return; };
                path
            };
            let status = video_states()
                .lock()
                .unwrap()
                .get(&path)
                .map(|state| state.status.clone())
                .unwrap_or_default();
            if status.starts_with("压制中") {
                show_info(
                    "正在压制",
                    "这个视频正在压制，不能从列表移除。需要中止整批请点「停止」。",
                );
                return;
            }
            {
                let mut items = video_items().lock().unwrap();
                if let Some(index) = items.iter().position(|item| *item == path) {
                    items.remove(index);
                }
                video_selected().lock().unwrap().remove(&path);
            }
            refresh_video_list(&ui);
            if running && status == "排队中" {
                ui.set_tool_status(
                    "已从列表移除；该视频仍在压制队列中，会继续压制。".into(),
                );
            } else {
                ui.set_tool_status("已从待处理列表移除。".into());
            }
        }
    });

    ui.on_tool_video_clear({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_tool_running() {
                show_info(
                    "压制进行中",
                    "压制过程中不能清空列表；可以逐行移除已完成或排队中的视频。",
                );
                return;
            }
            video_items().lock().unwrap().clear();
            video_selected().lock().unwrap().clear();
            refresh_video_list(&ui);
            ui.set_tool_status("待处理视频列表已清空。".into());
        }
    });

    ui.on_tool_image_add_files({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_tool_running() || ui.get_tool_image_loading() {
                return;
            }
            if let Some(files) = rfd::FileDialog::new()
                .set_title("添加图片")
                .add_filter("图片", &["jpg", "jpeg", "png", "webp", "bmp", "tif", "tiff"])
                .pick_files()
            {
                add_image_paths(&weak, files);
            }
        }
    });

    ui.on_tool_image_add_folder({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_tool_running() || ui.get_tool_image_loading() {
                return;
            }
            if let Some(folder) = rfd::FileDialog::new().set_title("添加图片文件夹").pick_folder() {
                add_image_paths(&weak, vec![folder]);
            }
        }
    });

    ui.on_tool_image_remove({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_tool_running() || ui.get_tool_image_loading() {
                return;
            }
            let index = index.max(0) as usize;
            // 列表行是底部筛选后的子集：先把行下标映射回原始文件再删，避免删错行。
            let Some(path) = image_visible_files(&ui).get(index).cloned() else {
                return;
            };
            {
                let mut files = tool_images().lock().unwrap();
                if let Some(position) = files.iter().position(|item| *item == path) {
                    files.remove(position);
                }
            }
            image_states().lock().unwrap().remove(&path);
            image_results().lock().unwrap().remove(&path);
            image_meta().lock().unwrap().remove(&path);
            refresh_image_list(&ui);
            ui.set_tool_status(format!("已移除 1 张；剩余 {} 张。", image_items_snapshot().len()).into());
        }
    });

    ui.on_tool_image_reveal({
        move |path| {
            let path = PathBuf::from(path.as_str());
            reveal_path_in_explorer(&path);
        }
    });

    ui.on_tool_image_clear({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_tool_running() || ui.get_tool_image_loading() {
                return;
            }
            tool_images().lock().unwrap().clear();
            image_states().lock().unwrap().clear();
            image_results().lock().unwrap().clear();
            image_meta().lock().unwrap().clear();
            ui.set_image_progress(0);
            ui.set_image_progress_text("0%".into());
            refresh_image_list(&ui);
            ui.set_tool_status("待处理图片列表已清空。".into());
        }
    });

    ui.on_tool_image_filter_set({
        let weak = weak.clone();
        move |kind| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_image_filter(kind);
            refresh_image_list(&ui);
        }
    });

    ui.on_image_open_options({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            IMAGE_START_AFTER_OPTIONS.store(false, Ordering::SeqCst);
            let state = image_options().lock().unwrap().clone();
            apply_image_options(&ui, &state);
            ui.set_image_options_open(true);
        }
    });

    ui.on_image_close_options({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            IMAGE_START_AFTER_OPTIONS.store(false, Ordering::SeqCst);
            let state = image_options().lock().unwrap().clone();
            apply_image_options(&ui, &state);
            ui.set_image_options_open(false);
        }
    });

    ui.on_image_confirm_options({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let state = read_image_options(&ui);
            *image_options().lock().unwrap() = state.clone();
            if state.remember {
                save_image_options(&state);
            }
            ui.set_image_options_open(false);
            if IMAGE_START_AFTER_OPTIONS.swap(false, Ordering::SeqCst) {
                start_image_compress(&weak);
            } else {
                ui.set_tool_status("操作选项已保存。".into());
            }
        }
    });

    ui.on_image_start({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_tool_running() {
                return;
            }
            if image_items_snapshot().is_empty() {
                show_error("请先把图片或文件夹添加到列表，再点「一键压缩」。");
                return;
            }
            // 每次压缩前都先弹出操作选项确认参数。
            IMAGE_START_AFTER_OPTIONS.store(true, Ordering::SeqCst);
            let state = image_options().lock().unwrap().clone();
            apply_image_options(&ui, &state);
            ui.set_image_options_open(true);
        }
    });

    ui.on_rs_browse_backup_source({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择要备份的文件")
                .pick_file()
            {
                ui.set_rs_backup_source(path.to_string_lossy().to_string().into());
                refresh_resobackup_info(&ui);
            }
        }
    });
    ui.on_rs_browse_backup_output({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择分片输出目录")
                .pick_folder()
            {
                ui.set_rs_backup_output(path.to_string_lossy().to_string().into());
                refresh_resobackup_info(&ui);
            }
        }
    });
    ui.on_rs_paste_backup_source({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = clipboard_file() {
                ui.set_rs_backup_source(path.to_string_lossy().to_string().into());
                refresh_resobackup_info(&ui);
            }
        }
    });
    ui.on_rs_paste_backup_output({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = clipboard_source() {
                ui.set_rs_backup_output(path.to_string_lossy().to_string().into());
                refresh_resobackup_info(&ui);
            }
        }
    });
    ui.on_rs_browse_restore_source({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择 .rsmeta 或 .rs.NNN 分片")
                .pick_file()
            {
                ui.set_rs_restore_source(path.to_string_lossy().to_string().into());
                refresh_resobackup_info(&ui);
            }
        }
    });
    ui.on_rs_paste_restore_source({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = clipboard_file() {
                ui.set_rs_restore_source(path.to_string_lossy().to_string().into());
                refresh_resobackup_info(&ui);
            }
        }
    });
    ui.on_rs_browse_restore_output({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择恢复输出目录")
                .pick_folder()
            {
                ui.set_rs_restore_output(path.to_string_lossy().to_string().into());
                refresh_resobackup_info(&ui);
            }
        }
    });
    ui.on_rs_paste_restore_output({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = clipboard_source() {
                ui.set_rs_restore_output(path.to_string_lossy().to_string().into());
                refresh_resobackup_info(&ui);
            }
        }
    });
    ui.on_rs_refresh_info({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            refresh_resobackup_info(&ui);
        }
    });
    ui.on_rs_reset({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_tool_running() {
                return;
            }
            reset_resobackup_fields(&ui);
        }
    });
    ui.on_rs_start_backup({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(source) = raw_path(&ui.get_rs_backup_source()) else {
                show_error("请选择要备份的文件。");
                return;
            };
            if !source.is_file() {
                show_error("要备份的源文件不存在。");
                return;
            }
            let shares = ui.get_rs_shares().max(0) as usize;
            let threshold = ui.get_rs_threshold().max(0) as usize;
            if !(3..=128).contains(&shares) {
                show_error("分片数需在 3–128 之间。");
                return;
            }
            if threshold == 0 || threshold > shares {
                show_error("恢复阈值需在 1 到分片数之间。");
                return;
            }
            let encrypt = ui.get_rs_encrypt();
            let password = ui.get_rs_password().to_string();
            if encrypt && password.is_empty() {
                show_error("已勾选加密，请填写密码。");
                return;
            }
            let encrypt_filename = ui.get_rs_encrypt_filename() && encrypt;
            start_resobackup(
                &weak,
                ResoBackupRequest {
                    restore: false,
                    source,
                    output: raw_path(&ui.get_rs_backup_output()),
                    shares,
                    threshold,
                    password,
                    encrypt,
                    encrypt_filename,
                },
            );
        }
    });
    ui.on_rs_start_restore({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(source) = raw_path(&ui.get_rs_restore_source()) else {
                show_error("请选择 .rsmeta 或 .rs.NNN 分片。");
                return;
            };
            if !source.is_file() {
                show_error("分片或元数据文件不存在。");
                return;
            }
            start_resobackup(
                &weak,
                ResoBackupRequest {
                    restore: true,
                    source,
                    output: raw_path(&ui.get_rs_restore_output()),
                    shares: 0,
                    threshold: 0,
                    password: ui.get_rs_restore_password().to_string(),
                    encrypt: false,
                    encrypt_filename: false,
                },
            );
        }
    });

    ui.on_image_browse_output({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = rfd::FileDialog::new().set_title("选择图片输出目录").pick_folder() {
                ui.set_image_output_dir(path.to_string_lossy().to_string().into());
            }
        }
    });

    ui.on_image_paste_output({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            match clipboard_source() {
                Some(path) => {
                    ui.set_image_output_dir(path.to_string_lossy().to_string().into());
                }
                None => {}
            }
        }
    });

    ui.on_image_paste_fail_dir({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            match clipboard_source() {
                Some(path) => {
                    ui.set_image_fail_dir(path.to_string_lossy().to_string().into());
                }
                None => {}
            }
        }
    });

    ui.on_vc_toggle_select({
        let weak = weak.clone();
        move |index, selected| {
            let Some(ui) = weak.upgrade() else { return; };
            let path = {
                let items = video_items().lock().unwrap();
                items.get(index.max(0) as usize).cloned()
            };
            let Some(path) = path else { return; };
            {
                let mut picked = video_selected().lock().unwrap();
                if selected {
                    picked.insert(path);
                } else {
                    picked.remove(&path);
                }
            }
            VIDEO_SELECT_ANCHOR.store(index.max(0), Ordering::SeqCst);
            refresh_video_list(&ui);
        }
    });

    ui.on_vc_row_click({
        let weak = weak.clone();
        move |index, ctrl, shift| {
            let Some(ui) = weak.upgrade() else { return; };
            video_select_click(&ui, index, ctrl, shift);
        }
    });

    ui.on_vc_range_select({
        let weak = weak.clone();
        move |start, delta_y, ctrl, shift| {
            let Some(ui) = weak.upgrade() else { return; };
            video_select_range(&ui, start, delta_y, ctrl, shift);
        }
    });

    ui.on_vc_select_all({
        let weak = weak.clone();
        move |selected| {
            let Some(ui) = weak.upgrade() else { return; };
            let items = video_items_snapshot();
            let mut picked = video_selected().lock().unwrap();
            if selected {
                picked.extend(items);
            } else {
                picked.clear();
            }
            drop(picked);
            refresh_video_list(&ui);
        }
    });

    ui.on_vc_remove_selected({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            let running = ui.get_tool_running();
            let (picked, busy_count, queued_count) = {
                let picked = video_selected().lock().unwrap().clone();
                let states = video_states().lock().unwrap();
                let busy_count = picked
                    .iter()
                    .filter(|path| {
                        states
                            .get(*path)
                            .is_some_and(|state| state.status.starts_with("压制中"))
                    })
                    .count();
                let queued_count = picked
                    .iter()
                    .filter(|path| {
                        states
                            .get(*path)
                            .is_some_and(|state| state.status == "排队中")
                    })
                    .count();
                (picked, busy_count, queued_count)
            };
            if picked.is_empty() {
                return;
            }
            if busy_count > 0 {
                show_info(
                    "正在压制",
                    &format!(
                        "选中的视频里有 {busy_count} 个正在压制，不能移除。请取消勾选，或等它完成后再清理列表。"
                    ),
                );
                return;
            }
            let removed = {
                let removed = picked.len();
                let mut items = video_items().lock().unwrap();
                items.retain(|path| !picked.contains(path));
                removed
            };
            video_selected().lock().unwrap().clear();
            VIDEO_SELECT_ANCHOR.store(-1, Ordering::SeqCst);
            refresh_video_list(&ui);
            if video_items().lock().unwrap().is_empty() {
                ui.set_vc_overall_progress(0);
                ui.set_vc_overall_text("0%（0/0）".into());
            }
            if running && queued_count > 0 {
                ui.set_tool_status(
                    format!(
                        "已移除选中的 {removed} 个视频；其中 {queued_count} 个排队任务仍会继续压制。"
                    )
                    .into(),
                );
            } else {
                ui.set_tool_status(format!("已移除选中的 {removed} 个视频。").into());
            }
        }
    });

    ui.on_vc_clear_list({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_tool_running() {
                show_info(
                    "压制进行中",
                    "压制过程中不能清空列表；可以逐行移除已完成或排队中的视频。",
                );
                return;
            }
            video_items().lock().unwrap().clear();
            video_selected().lock().unwrap().clear();
            VIDEO_SELECT_ANCHOR.store(-1, Ordering::SeqCst);
            video_states().lock().unwrap().clear();
            refresh_video_list(&ui);
            ui.set_vc_overall_progress(0);
            ui.set_vc_overall_text("0%（0/0）".into());
            ui.set_tool_status("待处理视频列表已清空。".into());
        }
    });

    ui.on_logs_clear({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            clear_logs_for_page(&ui, ui.get_current_page());
        }
    });

    ui.on_logs_copy({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            let lines = logs_for_page(&ui, ui.get_current_page());
            if lines.is_empty() {
                return;
            }
            let text = lines
                .iter()
                .map(|line| format!("[{}] {}", line.time, line.message))
                .collect::<Vec<_>>()
                .join("\r\n");
            let _ = clipboard_win::set_clipboard_string(&text);
        }
    });

    // ===== ⑧ 专用参数区 =====

    ui.on_vc_add_files({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_tool_running() || ui.get_tool_video_loading() {
                return;
            }
            let picked = rfd::FileDialog::new()
                .set_title("选择视频")
                .add_filter(
                    "视频文件",
                    &[
                        "mp4", "flv", "ts", "mkv", "mov", "avi", "wmv", "m4v", "webm", "m2ts",
                        "mts", "mpg", "mpeg", "3gp", "rmvb", "rm", "vob", "f4v", "asf", "ogv",
                    ],
                )
                .add_filter("所有文件", &["*"])
                .pick_files();
            if let Some(paths) = picked {
                add_video_paths(&weak, paths);
            }
        }
    });

    ui.on_vc_add_folder({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_tool_running() || ui.get_tool_video_loading() {
                return;
            }
            if let Some(folder) = rfd::FileDialog::new().set_title("选择视频文件夹").pick_folder() {
                add_video_paths(&weak, vec![folder]);
            }
        }
    });

    ui.on_vc_paste_output({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_tool_running() {
                return;
            }
            match clipboard_source() {
                Some(path) => {
                    ui.set_tool_output(path.to_string_lossy().to_string().into());
                    ui.set_tool_status("已粘贴输出目录；留空则成品写在源文件旁边。".into());
                }
                None => {}
            }
        }
    });

    ui.on_vc_start({
        let weak = weak.clone();
        move || start_video_batch(&weak)
    });

    ui.on_vc_stop({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if !ui.get_tool_running() || vc_stop().load(Ordering::SeqCst) {
                return;
            }
            vc_stop().store(true, Ordering::SeqCst);
            ui.set_tool_status("正在停止压制…".into());
            push_tool_log(&weak, "收到停止请求，正在结束当前 ffmpeg 进程。", 1);
        }
    });

    ui.on_vc_concurrency_changed(|_value| {
        VC_CONCURRENCY_TOUCHED.store(true, Ordering::SeqCst);
    });

    ui.on_vc_apply_preset({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_tool_running() || ui.get_vc_mode() != 2 {
                return;
            }
            let preset = {
                let presets = video_presets().lock().unwrap();
                let index = index.max(0) as usize;
                let Some(preset) = presets.get(index).cloned() else {
                    return;
                };
                preset
            };
            if ui.get_vc_codec() == preset.codec {
                // 编码格式没变，不会触发 codec-changed 回调，直接套用。
                apply_video_preset(&ui, &preset);
            } else {
                // Slint 的 codec-changed 回调是异步的：先把预设挂起，等回调真正执行时再套用，
                // 否则回调会把刚写入的质量 / preset 重置成新编码器的默认值。
                *vc_pending_preset().lock().unwrap() = Some(preset.clone());
                ui.set_vc_codec(preset.codec);
            }
        }
    });

    ui.on_vc_save_preset({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_tool_running() || ui.get_vc_mode() != 2 {
                return;
            }
            let codec = i32::from(ui.get_vc_codec());
            let quality = i32::from(ui.get_vc_quality()).clamp(0, 63);
            let preset = ui.get_vc_preset().to_string();
            if preset.is_empty() || preset == "检测中" || preset == "无" {
                show_error("当前 preset 还没准备好，无法保存预设。");
                return;
            }
            let codec_label = if codec == 1 { "AV1" } else { "H.265" };
            let name = format!("{codec_label} · Q{quality} · {preset}");
            let mut presets = video_presets().lock().unwrap().clone();
            if let Some(index) = presets.iter().position(|saved| {
                saved.codec == codec && saved.quality == quality && saved.preset == preset
            }) {
                drop(presets);
                ui.set_vc_saved_preset_index(index as i32);
                ui.set_tool_status(format!("该参数组合已保存：{name}").into());
                return;
            }
            presets.push(VideoPreset {
                name: name.clone(),
                codec,
                quality,
                preset: preset.clone(),
            });
            if let Err(error) = save_video_presets(&presets) {
                show_error(&error);
                return;
            }
            *video_presets().lock().unwrap() = presets;
            refresh_video_preset_list(&ui);
            let len = video_presets().lock().unwrap().len() as i32;
            ui.set_vc_saved_preset_index((len - 1).max(0));
            ui.set_tool_status(format!("已保存预设：{name}").into());
        }
    });

    ui.on_vc_delete_preset({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_tool_running() || ui.get_vc_mode() != 2 {
                return;
            }
            let mut presets = video_presets().lock().unwrap().clone();
            let index = index.max(0) as usize;
            if index >= presets.len() {
                return;
            }
            let removed = presets.remove(index);
            if let Err(error) = save_video_presets(&presets) {
                show_error(&error);
                return;
            }
            *video_presets().lock().unwrap() = presets;
            refresh_video_preset_list(&ui);
            let len = video_presets().lock().unwrap().len() as i32;
            ui.set_vc_saved_preset_index(if len == 0 {
                0
            } else {
                (index as i32).min(len - 1)
            });
            ui.set_tool_status(format!("已删除预设：{}", removed.name).into());
        }
    });

    ui.on_vc_mode_changed({
        let weak = weak.clone();
        move |_index| {
            if let Some(ui) = weak.upgrade() {
                refresh_video_param_ui(&ui);
                if !ui.get_tool_running() && ui.get_vc_mode() == 3 {
                    ui.set_tool_status("极速转封装：只换容器，不重新编码。".into());
                }
            }
        }
    });

    ui.on_vc_codec_changed({
        let weak = weak.clone();
        move |_index| {
            if let Some(ui) = weak.upgrade() {
                if let Some(preset) = vc_pending_preset().lock().unwrap().take() {
                    apply_video_preset(&ui, &preset);
                    return;
                }
                refresh_video_param_ui(&ui);
                // 自动切 H.265 的提示只在启动时有效；用户手动选 AV1 后要说明已改用软件编码，
                // 避免状态栏一直挂着「已自动切到 H.265」与实际编码格式矛盾。
                let set = encoder_set_slot().lock().unwrap().clone();
                if !ui.get_tool_running() {
                    if let Some(set) = set {
                        let av1_hw = set
                            .av1
                            .as_deref()
                            .map(encode::is_hardware)
                            .unwrap_or(false);
                        if ui.get_vc_codec() == 1 {
                            if !av1_hw {
                                ui.set_tool_status(
                                    "AV1 无硬件编码，使用软件 libsvtav1（preset 0~13）。".into(),
                                );
                            }
                        } else if ui.get_tool_status().contains("使用软件 libsvtav1") {
                            ui.set_tool_status("已切换到 H.265。".into());
                        }
                    }
                }
            }
        }
    });

    // ===== ⑨ 视频合并 =====

    ui.on_vm_add_files({
        let weak = weak.clone();
        move || vm_add_files_dialog(&weak)
    });

    ui.on_vm_add_folder({
        let weak = weak.clone();
        move || vm_add_folder_dialog(&weak)
    });

    ui.on_vm_remove_selected({
        let weak = weak.clone();
        move || vm_remove_selected(&weak)
    });

    ui.on_vm_clear_list({
        let weak = weak.clone();
        move || vm_clear_list(&weak)
    });

    ui.on_vm_redetect({
        let weak = weak.clone();
        move || vm_redetect(&weak)
    });

    ui.on_vm_browse_output({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_vm_running() || ui.get_vm_loading() {
                return;
            }
            if let Some(path) = rfd::FileDialog::new().set_title("选择输出目录").pick_folder() {
                ui.set_vm_output(path.to_string_lossy().to_string().into());
                ui.set_vm_status("已选择输出目录。".into());
            }
        }
    });

    ui.on_vm_browse_move({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_vm_running() || ui.get_vm_loading() {
                return;
            }
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择源视频移动目录")
                .pick_folder()
            {
                ui.set_vm_move_dir(path.to_string_lossy().to_string().into());
                ui.set_vm_status("已选择源视频移动目录。".into());
            }
        }
    });

    ui.on_vm_paste_move({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_vm_running() {
                return;
            }
            match clipboard_source() {
                Some(path) => {
                    ui.set_vm_move_dir(path.to_string_lossy().to_string().into());
                    ui.set_vm_status("已粘贴移动目录。".into());
                }
                None => {}
            }
        }
    });

    ui.on_vm_paste_output({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_vm_running() {
                return;
            }
            match clipboard_source() {
                Some(path) => {
                    ui.set_vm_output(path.to_string_lossy().to_string().into());
                    ui.set_vm_status("已粘贴输出目录。".into());
                }
                None => {}
            }
        }
    });

    ui.on_vm_scan({
        let weak = weak.clone();
        move || vm_scan(&weak, false)
    });

    ui.on_vm_start({
        let weak = weak.clone();
        move || vm_start(&weak)
    });

    ui.on_vm_stop({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if !ui.get_vm_running() {
                return;
            }
            vm_stop().store(true, Ordering::SeqCst);
            ui.set_vm_status("正在停止…".into());
            vm_push_log(&weak, "收到停止请求，正在结束当前 ffmpeg 进程。", 1);
        }
    });

    ui.on_vm_toggle({
        let weak = weak.clone();
        move |index| vm_toggle(&weak, index.max(0) as usize)
    });

    ui.on_vm_row_click({
        let weak = weak.clone();
        move |index, ctrl, shift| vm_select_click(&weak, index.max(0) as usize, ctrl, shift)
    });

    ui.on_vm_range_select({
        let weak = weak.clone();
        move |start, delta_y, ctrl, shift| {
            vm_select_range(&weak, start.max(0) as usize, delta_y, ctrl, shift)
        }
    });

    ui.on_vm_set_all({
        let weak = weak.clone();
        move |flag| vm_set_all(&weak, flag)
    });

    ui.on_vm_single_changed({
        let weak = weak.clone();
        move |flag| {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_vm_running() {
                return;
            }
            let mut guard = merge_plan().lock().unwrap();
            let Some(plan) = guard.as_mut() else { return; };
            plan.apply_single_default(flag);
            vm_refresh(&ui, plan);
        }
    });

    ui.on_vm_skip_long_changed({
        let weak = weak.clone();
        move |_flag| {
            // 与 Python 一致：切换选项后立即按新条件重新分组（保留其它勾选）
            let has_plan = merge_plan().lock().unwrap().is_some();
            if has_plan {
                vm_scan(&weak, false);
            }
        }
    });

    ui.on_vm_done_sound_changed({
        let weak = weak.clone();
        move |flag| {
            if let Some(ui) = weak.upgrade() {
                ui.set_vm_done_sound(flag);
            }
        }
    });

    ui.on_vm_files_dropped({
        let weak = weak.clone();
        move |paths| {
            let list: Vec<PathBuf> = paths.iter().map(|path| PathBuf::from(path.to_string())).collect();
            vm_add_paths(&weak, list);
        }
    });

    ui.on_vm_dropped_files({
        move |data| {
            let mut out: Vec<slint::SharedString> = Vec::new();
            if data.has_file_paths() {
                if let Ok(paths) = data.file_paths() {
                    for path in paths {
                        out.push(path.to_string_lossy().to_string().into());
                    }
                }
            }
            ModelRc::new(VecModel::from(out))
        }
    });

    ui.global::<FolderDrop>().on_paths(|data| {
        let mut out: Vec<slint::SharedString> = Vec::new();
        if data.has_file_paths() {
            if let Ok(paths) = data.file_paths() {
                for path in paths {
                    if path.is_dir() {
                        out.push(path.to_string_lossy().to_string().into());
                    }
                }
            }
        }
        ModelRc::new(VecModel::from(out))
    });

    ui.global::<FileDrop>().on_paths(|data| {
        let mut out: Vec<slint::SharedString> = Vec::new();
        if data.has_file_paths() {
            if let Ok(paths) = data.file_paths() {
                for path in paths {
                    // 文件输入框只接受文件；拖入目录时不填入。
                    if path.is_file() {
                        out.push(path.to_string_lossy().to_string().into());
                    }
                }
            }
        }
        ModelRc::new(VecModel::from(out))
    });

    ui.on_tool_page_changed({
        let weak = weak.clone();
        move |page| {
            if let Some(ui) = weak.upgrade() {
                apply_tool_defaults(&ui, page);
                // 页头收藏星要知道当前是哪一页
                ui.global::<Nav>().set_current_page(page);
            }
        }
    });

    // ===== ⑥ 文件名处理（序号重命名 + 添加 / 替换 / 删除） =====

    ui.on_edit_add_files({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_edit_running() {
                return;
            }
            if let Some(files) = rfd::FileDialog::new().set_title("添加文件").pick_files() {
                add_item_paths(&weak, files);
            }
        }
    });

    ui.on_edit_add_folder({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_edit_running() {
                return;
            }
            if let Some(folders) = rfd::FileDialog::new().set_title("添加文件夹").pick_folders() {
                add_item_paths(&weak, folders);
            }
        }
    });

    ui.on_edit_clear({
        let weak = weak.clone();
        move || clear_item_paths(&weak)
    });

    ui.on_edit_preview({
        let weak = weak.clone();
        move || preview_items(&weak)
    });

    ui.on_edit_execute({
        let weak = weak.clone();
        move || request_item_execute(&weak)
    });

    ui.on_edit_mode_changed({
        let weak = weak.clone();
        move |_| {
            let Some(ui) = weak.upgrade() else { return; };
            *edit_plan_slot().lock().unwrap() = None;
            ui.set_edit_rows(empty_rows());
            ui.set_edit_old_width(0.0);
            ui.set_edit_new_width(0.0);
            set_item_status(&ui, "已切换处理模式，请重新预览。");
        }
    });

    ui.on_edit_dirs_mode_changed({
        let weak = weak.clone();
        move |dirs| item_dirs_mode(&weak, dirs)
    });

    ui.on_edit_recursive_changed({
        let weak = weak.clone();
        move |value| item_recursive_mode(&weak, value)
    });

    ui.on_edit_files_dropped({
        let weak = weak.clone();
        move |paths| {
            let list: Vec<PathBuf> = paths.iter().map(|path| PathBuf::from(path.to_string())).collect();
            add_item_paths(&weak, list);
        }
    });

    ui.on_edit_dropped_files({
        move |data| {
            let mut out: Vec<slint::SharedString> = Vec::new();
            if data.has_file_paths() {
                if let Ok(paths) = data.file_paths() {
                    for path in paths {
                        out.push(path.to_string_lossy().to_string().into());
                    }
                }
            }
            ModelRc::new(VecModel::from(out))
        }
    });

    // 可编辑下拉：手输 / 选候选都会触发，清掉旧库路径并按新根目录刷新概况。
    ui.on_hash_source_edited({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                hash_source_changed(&ui);
            }
        }
    });

    ui.on_hash_browse_source({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if let Some(path) = rfd::FileDialog::new().set_title("选择扫描根目录").pick_folder() {
                ui.set_tool_source(path.to_string_lossy().to_string().into());
                hash_source_changed(&ui);
            }
        }
    });

    ui.on_hash_paste_source({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if let Some(path) = clipboard_source() {
                ui.set_tool_source(path.to_string_lossy().to_string().into());
                hash_source_changed(&ui);
            }
        }
    });

    ui.on_hash_open_manage({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            // 每次打开都是新的一次选择：不沿用上次关闭前的勾选。
            HASH_ROOT_SELECTION.lock().unwrap().clear();
            HASH_ROOT_ANCHOR.store(-1, Ordering::SeqCst);
            ui.set_hash_manage_selected(-1);
            disable_missing_hash_roots();
            refresh_hash_roots(&ui);
            ui.set_hash_manage_open(true);
            load_hash_roots();
            let count = HASH_ROOTS.lock().unwrap().len();
            hash_trace(
                &ui,
                0,
                format!("[操作] 打开管理扫描目录｜已登记={count} 条"),
            );
        }
    });

    ui.on_hash_start({
        let weak = weak.clone();
        move || start_hash_scan(&weak, false)
    });

    ui.on_hash_stop({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if !ui.get_tool_running() {
                hash_trace(&ui, 1, "[结果] 停止扫描：跳过（没有运行中的任务）");
                return;
            }
            hash_trace(&ui, 0, "[操作] 停止扫描｜发送取消请求");
            hashscan::request_cancel();
            ui.set_tool_status("正在停止…".into());
            update_hash_session_from_ui(&ui);
        }
    });

    ui.on_hash_view({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                load_hash_view(&ui);
            }
        }
    });

    ui.on_hash_check_selected({
        let weak = weak.clone();
        move || start_hash_check_selected(&weak)
    });

    ui.on_hash_fill({
        let weak = weak.clone();
        move || request_hash_fill(&weak)
    });

    ui.on_hash_merge({
        let weak = weak.clone();
        move || merge_hash_dbs(&weak)
    });

    ui.on_hash_parent({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                find_parent_hash_db(&ui);
            }
        }
    });

    ui.on_hash_search_run({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                run_hash_search(&ui);
            }
        }
    });

    ui.on_hash_search_reset({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            hash_trace(&ui, 0, "[操作] 重置搜索与筛选");
            reset_hash_search_state(&ui);
            refresh_hash_rows(&ui);
            ui.set_tool_status("已重置搜索与筛选。".into());
        }
    });

    ui.on_hash_search_kind_set({
        let weak = weak.clone();
        move |kind| {
            if let Some(ui) = weak.upgrade() {
                ui.set_hash_search_kind(kind);
                ui.set_hash_page(1);
                refresh_hash_rows(&ui);
            }
        }
    });

    ui.on_hash_search_scope_set({
        let weak = weak.clone();
        move |index| {
            if let Some(ui) = weak.upgrade() {
                ui.set_hash_search_scope(index);
                if index != 1 {
                    // 切回当前目录：立即恢复本库列表，不必等再次搜索。
                    HASH_MULTI_ACTIVE.store(false, Ordering::SeqCst);
                    HASH_MULTI_ROWS.lock().unwrap().clear();
                    ui.set_hash_page(1);
                    refresh_hash_rows(&ui);
                } else {
                    ui.set_tool_status("搜索范围：所有管理目录；点搜索开始跨库检索。".into());
                }
            }
        }
    });

    ui.on_hash_include_missing_changed({
        let weak = weak.clone();
        move |_value| {
            if let Some(ui) = weak.upgrade() {
                ui.set_hash_page(1);
                refresh_hash_rows(&ui);
            }
        }
    });

    ui.on_hash_slow_scan_changed({
        move |value| {
            HASH_SLOW_SCAN.store(value, Ordering::SeqCst);
        }
    });

    ui.on_hash_column_widths_changed({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                save_hash_column_widths(&ui);
            }
        }
    });

    ui.on_hash_sort_requested({
        let weak = weak.clone();
        move |column| {
            if let Some(ui) = weak.upgrade() {
                request_hash_sort(&ui, column);
            }
        }
    });

    ui.on_hash_export({        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                export_hash_csv(&ui);
            }
        }
    });

    ui.on_hash_page_prev({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_hash_page((ui.get_hash_page() - 1).max(1));
                refresh_hash_rows(&ui);
            }
        }
    });

    ui.on_hash_page_next({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_hash_page((ui.get_hash_page() + 1).min(ui.get_hash_pages().max(1)));
                refresh_hash_rows(&ui);
            }
        }
    });

    ui.on_hash_page_jump({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            let pages = ui.get_hash_pages().max(1);
            let requested = ui
                .get_hash_page_input()
                .trim()
                .parse::<i32>()
                .unwrap_or(ui.get_hash_page());
            let target = requested.clamp(1, pages);
            ui.set_hash_page(target);
            ui.set_hash_page_input(target.to_string().into());
            refresh_hash_rows(&ui);
        }
    });

    ui.on_hash_filter_set({
        let weak = weak.clone();
        move |kind| {
            if let Some(ui) = weak.upgrade() {
                ui.set_hash_filter(kind);
                ui.set_hash_page(1);
                refresh_hash_rows(&ui);
            }
        }
    });

    ui.on_hash_select_page({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if !ui.get_hash_rows_writable() && !ui.get_hash_selectable() {
                return;
            }
            // 当前页已经在模型里，直接用它，不再为了 500 行去克隆 / 过滤整张表。
            let page_rows: Vec<String> = ui
                .get_hash_rows()
                .iter()
                .map(|row| row.rel.to_lowercase())
                .collect();
            let mut selected = HASH_SELECTED.lock().unwrap();
            selected.clear();
            selected.extend(page_rows);
            drop(selected);
            refresh_hash_rows(&ui);
        }
    });

    ui.on_hash_select_all({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if !ui.get_hash_rows_writable() && !ui.get_hash_selectable() {
                return;
            }
            let all = hash_filtered_keys(&ui);
            let mut selected = HASH_SELECTED.lock().unwrap();
            selected.clear();
            selected.extend(all);
            drop(selected);
            refresh_hash_rows(&ui);
        }
    });

    ui.on_hash_select_none({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if !ui.get_hash_rows_writable() && !ui.get_hash_selectable() {
                return;
            }
            HASH_SELECTED.lock().unwrap().clear();
            refresh_hash_rows(&ui);
        }
    });

    ui.on_hash_write_db({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_hash_writing() {
                return;
            }
            if !ui.get_hash_rows_writable() {
                post_dialog_labels(
                    DialogKind::Info,
                    "写入数据库",
                    "当前列表不是可写回的只读检查结果。\n\n快速建档 / 完整建档的差异已经直接写进数据库，列表仅用于查看；\n「查看」读出的库内容也不能整体写回。\n\n需要写回差异时，请用【快速预检】或【完整检查】扫描，再勾选写入。",
                    false,
                    "确定",
                    "",
                );
                return;
            }
            let Some(source) = hash_source_root(&ui) else {
                show_error("请先选择扫描根目录。");
                return;
            };
            let db = hash_db_path(&source);
            if !HASH_PENDING_WRITE.load(Ordering::SeqCst) {
                post_dialog_labels(
                    DialogKind::Info,
                    "写入数据库",
                    "当前扫描结果里没有待写回的差异。\n\n快速建档/完整建档的修改会直接写入数据库，不需要再点这个按钮；\n快速预检/完整检查没有扫出差异时也无需写回。\n\n需要写回差异时，请用【快速预检】或【完整检查】扫描后再勾选。",
                    false,
                    "确定",
                    "",
                );
                return;
            }

            let page_diff = hash_diff_rows(hash_filtered_page_rows(&ui));
            let all_count = hash_filtered_count(&ui);
            let selected = HASH_SELECTED.lock().unwrap().clone();
            let checked_diff: Vec<hashscan::DiffRow> = HASH_ROWS
                .lock()
                .unwrap()
                .iter()
                .filter(|row| {
                    selected.contains(&row.rel_path.to_lowercase())
                        && row.kind != hashscan::DiffKind::Same
                })
                .cloned()
                .collect();

            if !checked_diff.is_empty() {
                let (added, changed, filled, removed) = hash_write_counts(&checked_diff);
                let message = if filled > 0 {
                    format!(
                        "把勾选的{} 条结果写回数据库?\n新增{}条，内容变更{}条，补哈希{}条，删除记录{}条\n涉及1个数据库：{}",
                        checked_diff.len(),
                        added,
                        changed,
                        filled,
                        removed,
                        db.display()
                    )
                } else {
                    format!(
                        "把勾选的{} 条差异写回数据库?\n新增{}条，内容变更{}条，删除记录{}条\n涉及1个数据库：{}",
                        checked_diff.len(),
                        added,
                        changed,
                        removed,
                        db.display()
                    )
                };
                *HASH_WRITE_CHOICE.lock().unwrap() = None;
                post_dialog_labels(
                    DialogKind::Confirm,
                    "写入数据库",
                    &message,
                    true,
                    "是",
                    "否",
                );
                *HASH_WRITE_CHOICE.lock().unwrap() = Some(HashWriteChoice {
                    page_rows: checked_diff,
                    all_rows: Vec::new(),
                    all_filter: None,
                    all_count: 0,
                    db,
                    note: "写入勾选差异",
                });
                return;
            }

            if all_count == 0 {
                post_dialog_labels(
                    DialogKind::Info,
                    "写入数据库",
                    "当前扫描结果里没有待写回的差异。\n\n快速建档/完整建档的修改会直接写入数据库，不需要再点这个按钮；\n快速预检/完整检查没有扫出差异时也无需写回。\n\n需要写回差异时，请用【快速预检】或【完整检查】扫描后再勾选。",
                    false,
                    "确定",
                    "",
                );
                return;
            }

            let message = format!(
                "当前没有勾选任何行。本页差异{}条；当前筛选下全部差异{}条。要写入哪一部分？\n\n(只想写一部分的话，先勾选再点「写入数据库」)",
                page_diff.len(),
                all_count
            );
            *HASH_WRITE_CHOICE.lock().unwrap() = None;
            post_dialog_three(
                DialogKind::Confirm,
                "写入数据库",
                &message,
                "写入本页差异",
                "否",
                "写入全部差异",
            );
            *HASH_WRITE_CHOICE.lock().unwrap() = Some(HashWriteChoice {
                page_rows: page_diff,
                all_rows: Vec::new(),
                all_filter: Some(hash_filter_snapshot(&ui)),
                all_count,
                db,
                note: "写入本页差异",
            });
        }
    });

    ui.on_hash_toggle_row({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            if !ui.get_hash_rows_writable() && !ui.get_hash_selectable() {
                return;
            }
            let Some(rel) = hash_visible_relative(&ui, index) else { return; };
            {
                let mut selected = HASH_SELECTED.lock().unwrap();
                let key = rel.to_lowercase();
                if !selected.remove(&key) {
                    selected.insert(key);
                }
            }
            HASH_SELECT_ANCHOR.store(index.max(0), Ordering::SeqCst);
            refresh_hash_rows(&ui);
        }
    });

    ui.on_hash_row_click({
        let weak = weak.clone();
        move |index, ctrl, shift| {
            let Some(ui) = weak.upgrade() else { return; };
            if !ui.get_hash_rows_writable() && !ui.get_hash_selectable() {
                return;
            }
            let rels: Vec<String> = ui
                .get_hash_rows()
                .iter()
                .map(|row| row.rel.to_lowercase())
                .collect();
            let Some(clicked) = rels.get(index.max(0) as usize).cloned() else {
                return;
            };
            let mut selected = HASH_SELECTED.lock().unwrap();
            if shift {
                let anchor = HASH_SELECT_ANCHOR.load(Ordering::SeqCst);
                let anchor = if anchor >= 0 && (anchor as usize) < rels.len() {
                    anchor as usize
                } else {
                    index.max(0) as usize
                };
                let current = index.max(0) as usize;
                let (start, end) = if anchor <= current {
                    (anchor, current)
                } else {
                    (current, anchor)
                };
                for rel in &rels[start..=end] {
                    selected.insert(rel.clone());
                }
            } else if ctrl {
                if !selected.remove(&clicked) {
                    selected.insert(clicked);
                }
                HASH_SELECT_ANCHOR.store(index.max(0), Ordering::SeqCst);
            } else {
                selected.clear();
                selected.insert(clicked);
                HASH_SELECT_ANCHOR.store(index.max(0), Ordering::SeqCst);
            }
            drop(selected);
            refresh_hash_rows(&ui);
        }
    });

    ui.on_hash_range_select({
        let weak = weak.clone();
        move |start, delta_y, ctrl, shift| {
            let Some(ui) = weak.upgrade() else { return; };
            if !ui.get_hash_rows_writable() && !ui.get_hash_selectable() {
                return;
            }
            let rels: Vec<String> = ui
                .get_hash_rows()
                .iter()
                .map(|row| row.rel.to_lowercase())
                .collect();
            if rels.is_empty() {
                return;
            }
            let start = start.max(0) as usize;
            if start >= rels.len() {
                return;
            }
            // 行高固定 36px：以起始行为原点，按纵向位移找框选末端。
            let step = (delta_y / 36.0).round() as isize;
            let end = (start as isize + step).clamp(0, rels.len() as isize - 1) as usize;
            let (low, high) = if start <= end {
                (start, end)
            } else {
                (end, start)
            };
            let mut selected = HASH_SELECTED.lock().unwrap();
            if shift {
                let anchor = HASH_SELECT_ANCHOR.load(Ordering::SeqCst);
                let anchor = if anchor >= 0 && (anchor as usize) < rels.len() {
                    anchor as usize
                } else {
                    start
                };
                let (low, high) = if anchor <= end {
                    (anchor, end)
                } else {
                    (end, anchor)
                };
                for rel in &rels[low..=high] {
                    selected.insert(rel.clone());
                }
            } else if ctrl {
                for rel in &rels[low..=high] {
                    selected.insert(rel.clone());
                }
                HASH_SELECT_ANCHOR.store(start as i32, Ordering::SeqCst);
            } else {
                selected.clear();
                for rel in &rels[low..=high] {
                    selected.insert(rel.clone());
                }
                HASH_SELECT_ANCHOR.store(start as i32, Ordering::SeqCst);
            }
            drop(selected);
            refresh_hash_rows(&ui);
        }
    });

    ui.on_hash_row_right_click({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            if !ui.get_hash_rows_writable() && !ui.get_hash_selectable() {
                return;
            }
            let Some(rel) = hash_visible_relative(&ui, index) else { return; };
            let key = rel.to_lowercase();
            let mut selected = HASH_SELECTED.lock().unwrap();
            // 右击未选中的行时独占选中；右击已选中的行保留现有多选。
            if !selected.contains(&key) {
                selected.clear();
                selected.insert(key);
            }
            HASH_SELECT_ANCHOR.store(index.max(0), Ordering::SeqCst);
            drop(selected);
            refresh_hash_rows(&ui);
        }
    });

    ui.on_hash_copy_path({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            if HASH_MULTI_ACTIVE.load(Ordering::SeqCst) {
                ui.set_tool_status("跨库结果是只读视图，请用「复制相对路径」。".into());
                return;
            }
            let Some(rel) = hash_visible_relative(&ui, index) else { return; };
            let Some(root) = hash_source_root(&ui) else { return; };
            let selected = HASH_SELECTED.lock().unwrap().clone();
            let mut rels: Vec<String> = ui
                .get_hash_rows()
                .iter()
                .filter(|row| selected.contains(&row.rel.to_lowercase()))
                .map(|row| row.rel.to_string())
                .collect();
            if rels.is_empty() {
                rels.push(rel);
            }
            let lines: Vec<String> = rels
                .iter()
                .map(|rel| root.join(rel.replace('\\', "/")).to_string_lossy().to_string())
                .collect();
            let _ = clipboard_win::set_clipboard_string(&lines.join("\r\n"));
            ui.set_tool_status(if lines.len() == 1 {
                format!("已复制完整路径：{}", lines[0]).into()
            } else {
                format!("已复制 {} 个完整路径", lines.len()).into()
            });
        }
    });

    ui.on_hash_copy_rel({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            let Some(rel) = hash_visible_relative(&ui, index) else { return; };
            let selected = HASH_SELECTED.lock().unwrap().clone();
            let mut rels: Vec<String> = ui
                .get_hash_rows()
                .iter()
                .filter(|row| selected.contains(&row.rel.to_lowercase()))
                .map(|row| row.rel.to_string())
                .collect();
            if rels.is_empty() {
                rels.push(rel);
            }
            let _ = clipboard_win::set_clipboard_string(&rels.join("\r\n"));
            ui.set_tool_status(if rels.len() == 1 {
                format!("已复制相对路径：{}", rels[0]).into()
            } else {
                format!("已复制 {} 个相对路径", rels.len()).into()
            });
        }
    });

    ui.on_hash_reveal({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            let Some(rel) = hash_visible_relative(&ui, index) else { return; };
            let Some(root) = hash_source_root(&ui) else { return; };
            let full = root.join(rel.replace('\\', "/"));
            reveal_path_in_explorer(&full);
        }
    });

    ui.on_hash_root_add({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            let Some(folder) = rfd::FileDialog::new().set_title("添加扫描目录").pick_folder() else {
                return;
            };
            let db = folder.join("filehash.db");
            {
                let mut roots = HASH_ROOTS.lock().unwrap();
                if roots.iter().any(|root| root.path == folder) {
                    ui.set_tool_status("该目录已在管理列表中。".into());
                    return;
                }
                roots.push(HashRootEntry {
                    path: folder,
                    db,
                    enabled: true,
                    checked: false,
                    last_scan: 0.0,
                    mode: String::new(),
                    files: 0,
                    active: 0,
                });
            }
            save_hash_roots();
            refresh_hash_roots(&ui);
        }
    });

    ui.on_hash_root_remove({
        let weak = weak.clone();
        move || {
            let Some(_ui) = weak.upgrade() else { return; };
            let selected = selected_hash_roots();
            if selected.is_empty() {
                show_info("移除目录", "请先选择要移除的目录（Ctrl / Shift 可多选）。");
                return;
            }
            let keys: Vec<String> = selected
                .iter()
                .map(|root| hash_path_key(&root.path))
                .collect();
            let message = format!(
                "从列表里移除选中的{}个目录?\n只删除配置文件里的记录，不会动硬盘上的文件和filehash.db。",
                selected.len()
            );
            *pending_slot().lock().unwrap() = Some(PendingAction::HashRootRemove(keys));
            post_dialog_labels(
                DialogKind::Confirm,
                "移除目录",
                &message,
                true,
                "是",
                "否",
            );
        }
    });

    ui.on_hash_root_toggle({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            let selected = selected_hash_roots();
            if selected.is_empty() {
                show_info("禁用 / 启用", "请先选择目录（Ctrl / Shift 可多选）。");
                return;
            }
            let keys: HashSet<String> = selected.iter().map(|root| hash_path_key(&root.path)).collect();
            let (mut off, mut on) = (0usize, 0usize);
            for root in HASH_ROOTS.lock().unwrap().iter_mut() {
                if keys.contains(&hash_path_key(&root.path)) {
                    root.enabled = !root.enabled;
                    if root.enabled { on += 1 } else { off += 1 }
                }
            }
            save_hash_roots();
            refresh_hash_roots(&ui);
            let parts = [
                if off > 0 { format!("已禁用 {off} 个") } else { String::new() },
                if on > 0 { format!("已启用 {on} 个") } else { String::new() },
            ];
            ui.set_tool_status(format!("{}（禁用的目录不参与跨库检索）", parts.iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join("、")).into());
        }
    });

    ui.on_hash_root_refresh({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                disable_missing_hash_roots();
                refresh_hash_roots(&ui);
                refresh_hash_info(&ui);
            }
        }
    });

    ui.on_hash_root_set_current({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            let Some(entry) = action_hash_root(&ui) else {
                show_info("设为扫描目录", "请先选择一个目录。");
                return;
            };
            ui.set_tool_source(entry.path.to_string_lossy().to_string().into());
            hash_source_changed(&ui);
            ui.set_hash_manage_open(false);
            HASH_ROOT_SELECTION.lock().unwrap().clear();
            HASH_ROOT_ANCHOR.store(-1, Ordering::SeqCst);
            ui.set_hash_manage_selected(-1);
            refresh_hash_roots(&ui);
            ui.set_tool_status(format!("已设为当前扫描目录：{}", entry.path.display()).into());
        }
    });

    ui.on_hash_root_select_all({
        let weak = weak.clone();
        move |checked| {
            let Some(ui) = weak.upgrade() else { return; };
            let len = HASH_ROOTS.lock().unwrap().len();
            if checked {
                *HASH_ROOT_SELECTION.lock().unwrap() = (0..len).collect();
                HASH_ROOT_ANCHOR.store(0, Ordering::SeqCst);
            } else {
                HASH_ROOT_SELECTION.lock().unwrap().clear();
                HASH_ROOT_ANCHOR.store(-1, Ordering::SeqCst);
            }
            refresh_hash_roots(&ui);
        }
    });

    ui.on_hash_root_select({
        let weak = weak.clone();
        move |index, ctrl, shift| {
            let Some(ui) = weak.upgrade() else { return; };
            hash_select_root(index.max(0) as usize, ctrl, shift);
            refresh_hash_roots(&ui);
        }
    });

    ui.on_hash_root_context({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            let index = index.max(0) as usize;
            load_hash_roots();
            if index >= HASH_ROOTS.lock().unwrap().len() {
                ui.set_hash_manage_menu_two(false);
                return;
            }
            // 桌面习惯：右键未选中的行时先把它设为唯一选中；右键已选中的行保留多选。
            {
                let mut selection = HASH_ROOT_SELECTION.lock().unwrap();
                if !selection.contains(&index) {
                    *selection = vec![index];
                    HASH_ROOT_ANCHOR.store(index as i32, Ordering::SeqCst);
                }
            }
            refresh_hash_roots(&ui);
            ui.set_hash_manage_selected(index as i32);
            let count = HASH_ROOT_SELECTION.lock().unwrap().len();
            ui.set_hash_manage_menu_two(count == 2);
        }
    });

    ui.on_hash_root_check({
        let weak = weak.clone();
        move |index, checked| {
            let Some(ui) = weak.upgrade() else { return; };
            hash_check_root(index.max(0) as usize, checked);
            refresh_hash_roots(&ui);
        }
    });

    ui.on_hash_root_check_duplicates({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            let selected = selected_hash_roots();
            if selected.is_empty() {
                show_info("检查重复", "请先选择要查重的目录（Ctrl / Shift 可多选）。");
                return;
            }
            let label = if selected.len() == 1 {
                selected[0].path.to_string_lossy().to_string()
            } else {
                format!("{} 个目录", selected.len())
            };
            ui.set_tool_status(format!("正在检查重复：{} 个库…", selected.len()).into());
            ui.set_tool_progress(0);
            ui.set_tool_progress_text("正在检查重复…".into());
            // 多个百万级库的 load_records + 全量 HashMap 合并 + 排序全部放后台；
            // 以前直接在 UI 线程做，两个大库就足以把窗口拖到「未响应」。
            let worker = weak.clone();
            std::thread::spawn(move || {
                // 多选时把各库的全部有效记录按 SHA256 合并：跨目录各一份的同内容文件也能找到，
                // 不能只在单个库里做 GROUP BY（那样每个库只有一份时永远不算重复）。
                let mut merged: HashMap<String, DupViewGroup> = HashMap::new();
                // 同一 SHA 下按完整路径去重。以前用 Vec::iter().any()，
                // 一个百万条同哈希的库会退化成 O(n²)，查重线程永远跑不完。
                let mut seen_paths: HashMap<String, HashSet<String>> = HashMap::new();
                for root in &selected {
                    let records = match hashscan::load_records(&root.db) {
                        Ok(records) => records,
                        Err(error) => {
                            push_tool_log(
                                &worker,
                                format!("检查重复：读取 {} 失败：{error}", root.path.display()),
                                2,
                            );
                            continue;
                        }
                    };
                    for record in records {
                        if record.kind == hashscan::DiffKind::Missing {
                            continue;
                        }
                        let Some(sha) = record
                            .sha256
                            .as_deref()
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                        else {
                            continue;
                        };
                        let key = sha.to_lowercase();
                        let full = root.path.join(record.rel_path.replace('\\', "/"));
                        let full_text = full.to_string_lossy().to_string();
                        if !seen_paths
                            .entry(key.clone())
                            .or_default()
                            .insert(full_text.clone())
                        {
                            continue;
                        }
                        let view = merged.entry(key).or_insert_with(|| DupViewGroup {
                            sha256: sha.to_string(),
                            size: record.size,
                            files: Vec::new(),
                        });
                        if let (Some(current), Some(candidate)) = (view.size, record.size) {
                            view.size = Some(current.max(candidate));
                        } else if view.size.is_none() {
                            view.size = record.size;
                        }
                        view.files.push(DupViewFile {
                            rel: record.rel_path,
                            full: full_text,
                            size: record.size,
                            mtime: record.mtime,
                        });
                    }
                }
                let mut groups: Vec<DupViewGroup> = merged
                    .into_values()
                    .filter(|group| group.files.len() > 1)
                    .collect();
                groups.sort_by(|a, b| {
                    b.size
                        .unwrap_or(0)
                        .cmp(&a.size.unwrap_or(0))
                        .then_with(|| a.sha256.cmp(&b.sha256))
                });
                let view = if groups.is_empty() {
                    None
                } else {
                    Some(build_hash_dup_view(&label, &groups))
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = worker.upgrade() else { return; };
                    ui.set_tool_progress(0);
                    ui.set_tool_progress_text("0%".into());
                    match view {
                        Some(view) => {
                            ui.set_tool_status(
                                format!("检查重复完成：{} 组", view.metas.len()).into(),
                            );
                            open_hash_duplicates(&ui, view);
                        }
                        None => {
                            ui.set_tool_status("检查重复完成：没有重复文件。".into());
                            show_info("检查重复", "没有发现重复文件。");
                        }
                    }
                });
            });
        }
    });

    ui.on_hash_root_check_mirror({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            let selected = selected_hash_roots();
            if selected.len() != 2 {
                show_info("检查不重复", "请选中两个目录再比对（Ctrl / Shift 多选）。");
                return;
            }
            open_hash_mirror(
                &ui,
                selected[0].path.clone(),
                selected[0].db.clone(),
                selected[1].path.clone(),
                selected[1].db.clone(),
            );
        }
    });

    ui.on_hash_mirror_close({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_hash_mirror_open(false);
            }
        }
    });

    ui.on_hash_mirror_set_filter({
        let weak = weak.clone();
        move |filter| {
            if let Some(ui) = weak.upgrade() {
                ui.set_hash_mirror_filter(filter);
                refresh_hash_mirror(&ui);
            }
        }
    });

    ui.on_hash_mirror_toggle_dir({
        let weak = weak.clone();
        move |key| {
            if let Some(ui) = weak.upgrade() {
                toggle_hash_mirror_dir(&ui, key.to_string());
            }
        }
    });

    ui.on_hash_mirror_expand_all({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                expand_all_hash_mirror_dirs(&ui);
            }
        }
    });

    ui.on_hash_mirror_collapse_all({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                collapse_all_hash_mirror_dirs(&ui);
            }
        }
    });

    ui.on_hash_mirror_set_mode({
        let weak = weak.clone();
        move |mode| {
            let Some(ui) = weak.upgrade() else { return; };
            {
                let mut context = HASH_MIRROR_CTX.lock().unwrap();
                if let Some(context) = context.as_mut() {
                    context.mode = mode;
                }
            }
            ui.set_hash_mirror_mode(mode);
            run_hash_mirror(&ui, false);
        }
    });

    ui.on_hash_mirror_swap({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            {
                let mut context = HASH_MIRROR_CTX.lock().unwrap();
                if let Some(value) = context.as_mut() {
                    std::mem::swap(&mut value.left_root, &mut value.right_root);
                    std::mem::swap(&mut value.left_db, &mut value.right_db);
                }
            }
            run_hash_mirror(&ui, false);
        }
    });

    ui.on_hash_mirror_export({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            let context = HASH_MIRROR_CTX.lock().unwrap().clone();
            let summary = HASH_MIRROR.lock().unwrap().clone();
            let (Some(context), Some(summary)) = (context, summary) else {
                show_info("导出镜像比对", "当前没有可比对的记录。");
                return;
            };
            let Some(path) = rfd::FileDialog::new()
                .set_title("导出镜像比对 CSV")
                .set_file_name("mirror-compare.csv")
                .add_filter("CSV", &["csv"])
                .save_file()
            else {
                return;
            };
            ui.set_tool_status("正在导出镜像比对 CSV…".into());
            let worker = weak.clone();
            std::thread::spawn(move || {
                let result = hashscan::export_mirror_csv(
                    &context.left_root,
                    &context.right_root,
                    &summary.rows,
                    &path,
                );
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = worker.upgrade() else { return; };
                    match result {
                        Ok(count) => ui.set_tool_status(
                            format!("已导出 {count} 条镜像比对记录：{}", path.display()).into(),
                        ),
                        Err(error) => {
                            ui.set_tool_status(format!("导出失败：{error}").into());
                            show_error(&error);
                        }
                    }
                });
            });
        }
    });

    ui.on_hash_mirror_open_left({
        let weak = weak.clone();
        move |rel| {
            let Some(ui) = weak.upgrade() else { return; };
            open_mirror_side_folder(&ui, "left", rel.as_str());
        }
    });

    ui.on_hash_mirror_open_right({
        let weak = weak.clone();
        move |rel| {
            let Some(ui) = weak.upgrade() else { return; };
            open_mirror_side_folder(&ui, "right", rel.as_str());
        }
    });

    ui.on_hash_mirror_copy_left({
        let weak = weak.clone();
        move |rel| {
            let Some(ui) = weak.upgrade() else { return; };
            copy_mirror_side_path(&ui, "left", rel.as_str());
        }
    });

    ui.on_hash_mirror_copy_right({
        let weak = weak.clone();
        move |rel| {
            let Some(ui) = weak.upgrade() else { return; };
            copy_mirror_side_path(&ui, "right", rel.as_str());
        }
    });

    ui.on_hash_mirror_select_row({
        let weak = weak.clone();
        move |left, right| {
            let Some(ui) = weak.upgrade() else { return; };
            let key = mirror_row_key(left.as_str(), right.as_str());
            *HASH_MIRROR_SELECTED.lock().unwrap() = Some(key);
            refresh_hash_mirror(&ui);
        }
    });

    ui.on_hash_mirror_sync_all({
        let weak = weak.clone();
        move |mode| {
            let Some(ui) = weak.upgrade() else { return; };
            prepare_mirror_sync(&ui, mode, MirrorSyncScope::All);
        }
    });

    ui.on_hash_mirror_sync_row({
        let weak = weak.clone();
        move |mode, left, right, is_dir| {
            let Some(ui) = weak.upgrade() else { return; };
            let scope = if is_dir {
                let rel = if !left.trim().is_empty() {
                    left.to_string()
                } else {
                    right.to_string()
                };
                MirrorSyncScope::Folder(rel)
            } else {
                MirrorSyncScope::Row {
                    left: left.to_string(),
                    right: right.to_string(),
                }
            };
            prepare_mirror_sync(&ui, mode, scope);
        }
    });

    ui.on_hash_dup_close({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                hide_hash_dup_notice(&ui);
                ui.set_hash_dup_open(false);
            }
        }
    });

    ui.on_hash_dup_copy({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            let path = hash_dup_path_at(index);
            if path.is_empty() {
                return;
            }
            match clipboard_win::set_clipboard_string(&path) {
                Ok(()) => ui.set_tool_status(format!("已复制完整路径：{path}").into()),
                Err(error) => show_error(&format!("复制失败：{error}")),
            }
        }
    });

    ui.on_hash_dup_reveal({
        let weak = weak.clone();
        move |index| {
            let Some(_ui) = weak.upgrade() else { return; };
            let full = hash_dup_path_at(index);
            if full.is_empty() {
                return;
            }
            reveal_path_in_explorer(Path::new(&full));
        }
    });

    ui.on_hash_dup_open_file({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            let full = hash_dup_path_at(index);
            if full.is_empty() {
                return;
            }
            // 资源管理器里双击同款：交给系统默认程序打开。
            match open_folder_shell(Path::new(&full)) {
                Ok(()) => ui.set_tool_status(format!("已打开文件：{full}").into()),
                Err(error) => show_error(&format!("打开文件失败：{error}\n{full}")),
            }
        }
    });

    ui.on_hash_dup_toggle_row({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            hash_dup_toggle_row(&ui, index);
        }
    });

    ui.on_hash_dup_toggle_group({
        let weak = weak.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else { return; };
            hash_dup_toggle_group(&ui, index);
        }
    });

    ui.on_hash_dup_select({
        let weak = weak.clone();
        move |command, group| {
            let Some(ui) = weak.upgrade() else { return; };
            hash_dup_apply_select(&ui, command, group);
        }
    });

    ui.on_hash_dup_action({
        let weak = weak.clone();
        move |kind| {
            let Some(ui) = weak.upgrade() else { return; };
            hash_dup_request_action(&ui, kind);
        }
    });
    ui.on_hash_dup_notice_confirm({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            let action = take_hash_dup_notice_action();
            hide_hash_dup_notice(&ui);
            if let Some(action) = action {
                run_hash_dup_action(&weak, action);
            }
        }
    });
    ui.on_hash_dup_notice_cancel_clicked({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            take_hash_dup_notice_action();
            hide_hash_dup_notice(&ui);
        }
    });

    ui.on_hash_root_scan_history({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            let selected = selected_hash_roots();
            let (roots, scope) = if selected.is_empty() {
                let enabled: Vec<HashRootEntry> = HASH_ROOTS
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|root| root.enabled)
                    .cloned()
                    .collect();
                (
                    enabled,
                    "全部启用目录（未勾选任何目录）".to_string(),
                )
            } else {
                let count = selected.len();
                (selected, format!("勾选的 {count} 个目录"))
            };
            if roots.is_empty() {
                show_info(
                    "扫描记录",
                    "没有可查看的目录：未勾选任何目录时，会读取全部启用目录；请先在管理列表里启用目录。",
                );
                return;
            }
            ui.set_tool_status(format!("正在读取扫描记录：{}…", scope).into());
            let worker = weak.clone();
            std::thread::spawn(move || {
                // 扫描记录存在各扫描根目录的 filehash.db 里；多库按完成时间合并排序。
                // 目录多 / 库在网络盘时，逐个 read_history 可能持续数秒，全部放后台。
                let mut records: Vec<(hashscan::HistoryEntry, String)> = Vec::new();
                for root in &roots {
                    match hashscan::read_history(&root.db, 1000) {
                        Ok(rows) => {
                            for row in rows {
                                records.push((row, root.path.to_string_lossy().to_string()));
                            }
                        }
                        Err(error) => push_tool_log(
                            &worker,
                            format!("读取扫描记录失败：{}（{}）", root.path.display(), error),
                            2,
                        ),
                    }
                }
                records.sort_by(|a, b| {
                    b.0.finished_at
                        .partial_cmp(&a.0.finished_at)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.0.id.cmp(&a.0.id))
                });
                let mut done = 0usize;
                let mut aborted = 0usize;
                let mut bad = 0usize;
                let model: Vec<HashHistoryRow> = records
                    .iter()
                    .map(|(record, root_path)| {
                        let (status, kind) = hash_history_status(&record.status);
                        match record.status.as_str() {
                            "done" | "ok" => done += 1,
                            "aborted" => aborted += 1,
                            "partial" | "error" => bad += 1,
                            _ => {}
                        }
                        HashHistoryRow {
                            time: hash_relative_time(record.finished_at).into(),
                            op: hash_history_op_name(&record.op).into(),
                            status: status.into(),
                            count: if record.total > 0 {
                                format!("{} / {}", record.processed, record.total).into()
                            } else {
                                record.processed.to_string().into()
                            },
                            changes: format!("{} / {} / {}", record.added, record.updated, record.removed).into(),
                            failed: record.failed.to_string().into(),
                            detail: record.detail.clone().into(),
                            root_path: root_path.clone().into(),
                            kind,
                        }
                    })
                    .collect();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = worker.upgrade() else { return; };
                    ui.set_hash_history_rows(ModelRc::new(VecModel::from(model)));
                    ui.set_hash_history_summary(
                        format!(
                            "范围：{scope} · 共 {} 条记录 · 完成 {} · 未完成 {} · 失败/部分完成 {}",
                            records.len(), done, aborted, bad
                        )
                        .into(),
                    );
                    ui.set_hash_history_open(true);
                    ui.set_tool_status("扫描记录已加载".into());
                });
            });
        }
    });

    ui.on_hash_history_close({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_hash_history_open(false);
            }
        }
    });

    ui.on_hash_root_open_folder({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if let Some(target) = action_hash_root(&ui) {
                let _ = std::process::Command::new("explorer.exe")
                    .arg(target.path.to_string_lossy().to_string())
                    .spawn();
            }
        }
    });

    ui.on_hash_root_close({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                HASH_ROOT_SELECTION.lock().unwrap().clear();
                HASH_ROOT_ANCHOR.store(-1, Ordering::SeqCst);
                ui.set_hash_manage_selected(-1);
                ui.set_hash_manage_open(false);
                refresh_hash_roots(&ui);
            }
        }
    });

    ui.on_dialog_primary({
        let weak = weak.clone();
        move || {
            let write = HASH_WRITE_CHOICE.lock().unwrap().take();
            if let Some(ui) = weak.upgrade() {
                hide_dialog(&ui);
                if let Some(choice) = write {
                    write_hash_rows(&ui, choice.db, choice.page_rows, choice.note);
                    return;
                }
            }
            let action = pending_slot().lock().unwrap().take();
            match action {
                Some(PendingAction::Empty(source)) => begin_empty(&weak, source),
                Some(PendingAction::Tool(request)) => begin_tool(&weak, request),
                Some(PendingAction::Rename(plan)) => execute_rename_plan(&weak, plan),
                Some(PendingAction::RenameTool(plan)) => execute_tool_plan(&weak, plan),
                Some(PendingAction::ItemPlan) => run_item_plan(&weak),
                Some(PendingAction::MergeRun(run)) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_vm_running(true);
                        ui.set_vm_status("正在合并…".into());
                    }
                    let worker = weak.clone();
                    let run = *run;
                    std::thread::spawn(move || {
                        vm_execute_plan(worker, run.plan, run.options, run.key, run.param_key)
                    });
                }
                Some(PendingAction::HashFill) => start_hash_scan(&weak, true),
                Some(PendingAction::HashMerge(plan)) => execute_hash_merge(&weak, *plan),
                Some(PendingAction::HashMergeScan(source)) => merge_hash_dbs_scan(&weak, source),
                Some(PendingAction::HashParentScan(source)) => {
                    start_parent_hash_search(&weak, source);
                }
                Some(PendingAction::HashRootRemove(keys)) => {
                    if let Some(ui) = weak.upgrade() {
                        let removed = remove_hash_roots(&ui, &keys);
                        ui.set_tool_status(
                            format!("已从管理列表移除 {removed} 个目录（不删硬盘文件）").into(),
                        );
                    }
                }
                Some(PendingAction::HashMirrorSync(plan)) => execute_mirror_sync(&weak, *plan),
                Some(PendingAction::DupRecycle(paths)) => execute_duplicate_recycle(&weak, paths),
                Some(PendingAction::DupMove(pairs)) => execute_duplicate_move(&weak, pairs),
                Some(PendingAction::HashDupMove(pairs)) => execute_hash_dup_move(&weak, pairs),
                Some(PendingAction::HashDupDelete(paths)) => execute_hash_dup_delete(&weak, paths),
                Some(PendingAction::HashDupRecycle(paths)) => {
                    execute_hash_dup_recycle(&weak, paths)
                }
                Some(PendingAction::HashDupLink { hard, items }) => {
                    execute_hash_dup_link(&weak, hard, items)
                }
                None => {}
            }
        }
    });

    ui.on_dialog_secondary({
        let weak = weak.clone();
        let rename_plan = rename_plan.clone();
        move || {
            HASH_WRITE_CHOICE.lock().unwrap().take();
            if let Some(ui) = weak.upgrade() {
                hide_dialog(&ui);
            }
            match pending_slot().lock().unwrap().take() {
                Some(PendingAction::Rename(plan)) => {
                    *rename_plan.lock().unwrap() = Some(plan);
                }
                Some(PendingAction::RenameTool(_))
                | Some(PendingAction::Tool(_))
                | Some(PendingAction::Empty(_))
                | Some(PendingAction::ItemPlan)
                | Some(PendingAction::MergeRun(_))
                | Some(PendingAction::HashFill)
                | Some(PendingAction::HashMerge(_))
                | Some(PendingAction::HashMergeScan(_))
                | Some(PendingAction::HashParentScan(_))
                | Some(PendingAction::HashRootRemove(_))
                | Some(PendingAction::HashMirrorSync(_))
                | Some(PendingAction::DupRecycle(_))
                | Some(PendingAction::DupMove(_))
                | Some(PendingAction::HashDupMove(_))
                | Some(PendingAction::HashDupDelete(_))
                | Some(PendingAction::HashDupRecycle(_))
                | Some(PendingAction::HashDupLink { .. })
                | None => {}
            }
        }
    });

    ui.on_dialog_tertiary({
        let weak = weak.clone();
        move || {
            let write = HASH_WRITE_CHOICE.lock().unwrap().take();
            if let Some(ui) = weak.upgrade() {
                hide_dialog(&ui);
                if let Some(choice) = write {
                    if !choice.all_rows.is_empty() || choice.all_count == 0 {
                        write_hash_rows(&ui, choice.db, choice.all_rows, "写入全部差异");
                        return;
                    }
                    let Some(snapshot) = choice.all_filter else {
                        return;
                    };
                    // 用户明确选“写入全部差异”后才在后台把整张筛选结果取出来；
                    // 确认框弹出时只统计数量，不在 UI 线程预先克隆几十万行。
                    ui.set_tool_status("正在整理全部差异，请稍候…".into());
                    let worker = weak.clone();
                    std::thread::spawn(move || {
                        let rows = hash_filtered_diff_rows_with(&snapshot);
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(ui) = worker.upgrade() else { return; };
                            write_hash_rows(&ui, choice.db, rows, "写入全部差异");
                        });
                    });
                }
            }
        }
    });

    // 调试构建：用环境变量模拟拖入并自动开始，便于本地回归（release 不包含）。
    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var("FT_TEST_PAGE") {
        if let Ok(page) = raw.trim().parse::<i32>() {
            ui.set_current_page(page);
        }
    }

    // 调试构建：FT_MIRROR_AUTO=1 时用前两个扫描目录直接打开镜像比对，便于本地回归。
    #[cfg(debug_assertions)]
    if std::env::var_os("FT_MIRROR_AUTO").is_some() {
        refresh_hash_roots(&ui);
        let entries = HASH_ROOTS.lock().unwrap().clone();
        if entries.len() >= 2 {
            open_hash_mirror(
                &ui,
                entries[1].path.clone(),
                entries[1].db.clone(),
                entries[0].path.clone(),
                entries[0].db.clone(),
            );
        }
    }

    apply_tool_defaults(&ui, ui.get_current_page());

    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var("FT_TEST_HASH") {
        if !raw.trim().is_empty() {
            let source = PathBuf::from(&raw);
            // 默认 2 = 完整建档；FT_TEST_HASH_MODE 可指定 0/1/3/4，便于回归
            // 「完整检查」这类只读模式（release 不包含本钩子）。
            let mode_index = std::env::var("FT_TEST_HASH_MODE")
                .ok()
                .and_then(|value| value.trim().parse::<i32>().ok())
                .unwrap_or(2);
            ui.set_current_page(20);
            let weak = ui.as_weak();
            let source_text = raw.clone();
            let db_text = source.join("filehash.db").to_string_lossy().to_string();
            slint::Timer::single_shot(std::time::Duration::from_millis(300), {
                let weak = weak.clone();
                let source_text = source_text.clone();
                move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_tool_source(source_text.clone().into());
                        ui.set_tool_output(db_text.clone().into());
                        ui.set_tool_select(mode_index);
                        ui.set_tool_check1(true);
                        refresh_hash_info(&ui);
                    }
                }
            });
            slint::Timer::single_shot(std::time::Duration::from_millis(700), move || {
                start_hash_scan(&weak, false);
            });
        }
    }

    // 调试构建：FT_DUP_DEMO=<目录> 时递归收集目录下的文件、按大小分组（大小相同视为同一组），
    // 直接打开「检查重复」窗口，方便本地回归右键菜单与批量操作（release 不包含）。
    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var("FT_DUP_DEMO") {
        let root = PathBuf::from(raw.trim());
        let mut files: Vec<PathBuf> = Vec::new();
        let mut pending = vec![root.clone()];
        while let Some(dir) = pending.pop() {
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.is_file() {
                    files.push(path);
                }
            }
        }
        fsops::sort_natural(&mut files);
        let mut buckets: std::collections::BTreeMap<u64, Vec<PathBuf>> =
            std::collections::BTreeMap::new();
        for path in files {
            if let Ok(meta) = fs::metadata(&path) {
                buckets.entry(meta.len()).or_default().push(path);
            }
        }
        let mut groups: Vec<DupViewGroup> = Vec::new();
        for (size, paths) in buckets {
            if paths.len() < 2 {
                continue;
            }
            let views: Vec<DupViewFile> = paths
                .iter()
                .map(|path| DupViewFile {
                    rel: path
                        .strip_prefix(&root)
                        .unwrap_or(path)
                        .to_string_lossy()
                        .to_string(),
                    full: path.to_string_lossy().to_string(),
                    size: Some(size),
                    mtime: fs::metadata(path)
                        .ok()
                        .and_then(|meta| meta.modified().ok())
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|span| span.as_secs_f64()),
                })
                .collect();
            groups.push(DupViewGroup {
                sha256: format!("{:064x}", groups.len() + 1),
                size: Some(size),
                files: views,
            });
        }
        if !groups.is_empty() {
            let weak = ui.as_weak();
            let label = root.to_string_lossy().to_string();
            slint::Timer::single_shot(std::time::Duration::from_millis(600), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_current_page(20);
                    let view = build_hash_dup_view(&label, &groups);
                    open_hash_duplicates(&ui, view);
                    // 回归用：顺便打开「管理扫描目录」，验证检查重复窗口压在它上面。
                    if std::env::var_os("FT_DUP_ROOT").is_some() {
                        ui.set_hash_manage_open(true);
                    }
                }
            });
        }
    }

    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var("FT_TEST_MIRROR") {
        let parts: Vec<_> = raw.split(';').filter(|part| !part.trim().is_empty()).collect();
        if parts.len() >= 2 {
            let mut left = None;
            let mut right = None;
            for (index, part) in parts.iter().take(2).enumerate() {
                let root = PathBuf::from(part.trim());
                let db = root.join("filehash.db");
                let mut log = |_: String, _: u8| {};
                let _ = hashscan::run(
                    hashscan::Options {
                        source: root.clone(),
                        db: db.clone(),
                        mode: hashscan::Mode::Full,
                        recursive: true,
                        sample_percent: 0,
                        slow: true,
                    },
                    &mut log,
                );
                let entry = HashRootEntry {
                    path: root,
                    db,
                    enabled: true,
                    checked: true,
                    last_scan: 0.0,
                    mode: String::new(),
                    files: 0,
                    active: 0,
                };
                if index == 0 {
                    left = Some(entry);
                } else {
                    right = Some(entry);
                }
            }
            if let (Some(left), Some(right)) = (left, right) {
                *HASH_ROOTS.lock().unwrap() = vec![left.clone(), right.clone()];
                let _ = HASH_ROOTS_LOADED.set(());
                let weak = ui.as_weak();
                slint::Timer::single_shot(std::time::Duration::from_millis(700), move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_current_page(20);
                        refresh_hash_roots(&ui);
                        open_hash_mirror(&ui, left.path, left.db, right.path, right.db);
                    }
                });
            }
        }
    }

    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var("FT_TEST_IMAGES") {
        let paths: Vec<PathBuf> = raw
            .split(';')
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .collect();
        if !paths.is_empty() {
            ui.set_current_page(13);
            ui.set_tool_log_expanded(false);
            let weak = ui.as_weak();
            slint::Timer::single_shot(std::time::Duration::from_millis(300), move || {
                add_image_paths(&weak, paths);
            });
        }
    }

    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var("FT_TEST_MERGE") {
        let paths: Vec<PathBuf> = raw
            .split(';')
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .collect();
        if !paths.is_empty() {
            ui.set_current_page(8);
            ui.set_tool_log_expanded(false);
            let weak = ui.as_weak();
            slint::Timer::single_shot(std::time::Duration::from_millis(200), move || {
                vm_add_paths(&weak, paths);
                if std::env::var("FT_TEST_MERGE_SCAN").ok().as_deref() == Some("1") {
                    let scan = weak.clone();
                    slint::Timer::single_shot(std::time::Duration::from_millis(1500), move || {
                        let auto_run = std::env::var("FT_TEST_MERGE_RUN").ok().as_deref() == Some("1");
                        vm_scan(&scan, auto_run);
                    });
                }
            });
        }
    }

    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var("FT_TEST_VIDEO") {
        let paths: Vec<PathBuf> = raw
            .split(';')
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .collect();
        if !paths.is_empty() {
            ui.set_current_page(7);
            ui.set_tool_log_expanded(false);
            add_video_paths(&ui.as_weak(), paths);
            let weak = ui.as_weak();
            slint::Timer::single_shot(std::time::Duration::from_millis(900), move || {
                let Some(ui) = weak.upgrade() else { return; };
                ui.set_tool_log_expanded(false);
                ui.set_vc_mode(2);
                ui.set_vc_quality(30);
                ui.set_vc_concurrency(2);
                if std::env::var("FT_TEST_AUTOSTART").ok().as_deref() == Some("1") {
                    let worker = weak.clone();
                    slint::Timer::single_shot(std::time::Duration::from_millis(6000), move || {
                        start_video_batch(&worker);
                    });
                }
            });
        }
    }

    refresh_ae_ui(&ui);
    let audio_schedule_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        audio_schedule_timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_secs(15),
            move || {
                audio_schedule_tick(&weak);
            },
        );
    }

    ui.run()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        audio_config_from_settings, audio_config_section, audio_schedule_status_text,
        build_hash_dup_view, build_mirror_tree, filter_item_paths, flatten_mirror_tree,
        format_thousands, hash_dup_selection_after, hash_dup_summary, hash_mirror_file_row,
        hash_plain_path, hash_relative_time_at, hash_repair_stored_path, hash_row_matches,
        hash_sort_optional, hash_write_counts, image_options_from_value, image_options_json,
        sort_pages_by_catalog, wrap_dialog_message, write_change_roots_file, AudioScheduleState,
        DupViewFile, DupViewGroup, HashDupEntry, ImageOptionsState, NavEntry, HASH_DUP_MAX_ROWS,
    };
    use crate::hashscan::{DiffKind, DiffRow, MirrorKind, MirrorRow};
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    #[test]
    fn favorites_follow_tool_sequence_not_insert_order() {
        let catalog = vec![
            NavEntry { num: "01".into(), label: "文件分组".into(), page: 0 },
            NavEntry { num: "02".into(), label: "文件名添加路径".into(), page: 1 },
            NavEntry { num: "20".into(), label: "硬盘哈希扫描".into(), page: 20 },
            NavEntry { num: "22".into(), label: "硬盘分析".into(), page: 22 },
        ];
        let mut pages = vec![22, 20, 1];
        sort_pages_by_catalog(&mut pages, &catalog);
        assert_eq!(pages, vec![1, 20, 22]);
    }

    #[test]
    fn saving_change_roots_creates_missing_config_dir() {
        let base = std::env::temp_dir().join(format!(
            "ft_change_roots_missing_dir_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let path = base.join("FileToolbox-Rust").join("change_roots.txt");
        let roots = vec!["D:\\素材".to_string(), "E:\\归档".to_string()];

        write_change_roots_file(&path, &roots).expect("父目录不存在时应自动创建并保存");

        assert_eq!(std::fs::read_to_string(&path).unwrap(), roots.join("\n"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn audio_config_never_restores_or_persists_schedule() {
        let settings = serde_json::json!({
            "audio_extract": {
                "dirs": [
                    {
                        "path": "D:\\素材",
                        "recursive": false,
                        "keep_structure": true,
                        "skip_existing": false,
                        "move_to_tts": true
                    }
                ],
                "schedule": {
                    "enabled": true,
                    "time": "02:30",
                    "daily": true,
                    "next_fire": 4102444800i64
                }
            },
            "compress": { "quality": 80 }
        });
        let map = settings.as_object().unwrap();
        let (config, had_legacy) = audio_config_from_settings(map);
        assert!(had_legacy);
        assert_eq!(config.dirs.len(), 1);
        assert_eq!(config.dirs[0].path, "D:\\素材");
        assert!(!config.dirs[0].skip_existing);
        assert!(config.dirs[0].move_to_tts);
        assert!(!config.schedule.enabled);
        assert_eq!(config.schedule.time, "01:00");
        assert!(!config.schedule.daily);
        assert_eq!(config.schedule.next_fire, None);

        let section = audio_config_section(&config);
        assert!(section.get("schedule").is_none());
        assert_eq!(section["dirs"].as_array().unwrap().len(), 1);

        let status = audio_schedule_status_text(&AudioScheduleState {
            enabled: true,
            time: "02:30".into(),
            daily: true,
            next_fire: Some(4102444800),
        });
        assert!(status.contains("仅当前窗口"));

        let plain = serde_json::json!({ "audio_extract": { "dirs": [] } });
        let (_, had_legacy) = audio_config_from_settings(plain.as_object().unwrap());
        assert!(!had_legacy);
    }

    #[test]
    fn formats_counts_with_thousands_separators() {
        assert_eq!(format_thousands(0), "0");
        assert_eq!(format_thousands(999), "999");
        assert_eq!(format_thousands(100_000), "100,000");
        assert_eq!(format_thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn image_options_roundtrip_keeps_compress_settings() {
        let mut state = ImageOptionsState::default();
        state.quality = 83;
        state.encoder = 1;
        state.output_dir = "D:\\out".into();
        state.remember = true;

        let value = image_options_json(&state);
        let parsed = image_options_from_value(&value).expect("compress section");
        assert_eq!(parsed.quality, 83);
        assert_eq!(parsed.encoder, 1);
        assert_eq!(parsed.output_dir, "D:\\out");
        assert!(parsed.remember);
        assert!(parsed.enable_log);
    }

    #[test]
    fn legacy_image_options_without_log_schema_forces_log() {
        let value = serde_json::json!({
            "quality": 91,
            "enable_compress": true,
            "enable_log": false,
        });
        let parsed = image_options_from_value(&value).expect("legacy object");
        assert_eq!(parsed.quality, 91);
        assert!(parsed.enable_log);
    }

    /// 补哈希是「库内缺 SHA256 被补算」，不是文件变更：必须单独成类。
    /// 这里锁住筛选索引（2 变更 / 4 补哈希 / 5 已计算 / 6 未计算）与写库分项口径，
    /// 防止以后又把 Filled 并回「变更」。
    #[test]
    fn filled_hash_rows_stay_out_of_changed_filter() {
        let row = |kind: DiffKind, sha: Option<String>| DiffRow {
            kind,
            rel_path: "a.txt".into(),
            root: String::new(),
            size: Some(1),
            mtime: Some(1.0),
            last_hash_time: None,
            sha256: sha,
            note: String::new(),
        };
        let changed = row(DiffKind::Changed, Some("b".repeat(64)));
        let filled = row(DiffKind::Filled, Some("a".repeat(64)));
        let unhashed = row(DiffKind::New, None);

        // 变更页签只装真变化；补哈希页签只装补算的行。
        assert!(hash_row_matches(&changed, "", 0, true, 2));
        assert!(!hash_row_matches(&filled, "", 0, true, 2));
        assert!(!hash_row_matches(&changed, "", 0, true, 4));
        assert!(hash_row_matches(&filled, "", 0, true, 4));
        // 已计算 / 未计算仍按 SHA256 是否已有值判定，与上面正交。
        assert!(hash_row_matches(&filled, "", 0, true, 5));
        assert!(!hash_row_matches(&filled, "", 0, true, 6));
        assert!(hash_row_matches(&unhashed, "", 0, true, 6));
        // 全部页签照旧收全部结果。
        assert!(hash_row_matches(&filled, "", 0, true, 0));

        // 写库确认框把补哈希单列，不再混进「更新」。
        let (added, changed_n, filled_n, removed) =
            hash_write_counts(&[changed, filled, unhashed]);
        assert_eq!((added, changed_n, filled_n, removed), (1, 1, 1, 0));
    }

    #[test]
    fn duplicate_view_caps_ui_rows() {
        let files: Vec<DupViewFile> = (0..HASH_DUP_MAX_ROWS + 100)
            .map(|index| DupViewFile {
                rel: format!("d/f{index:07}.bin"),
                full: format!("C:\\test\\d\\f{index:07}.bin"),
                size: Some(1024),
                mtime: None,
            })
            .collect();
        let group = DupViewGroup {
            sha256: "a".repeat(64),
            size: Some(1024),
            files,
        };
        let view = build_hash_dup_view("C:\\test", &[group]);
        assert_eq!(view.metas.len(), 1);
        // 一条组头 + 最多 HASH_DUP_MAX_ROWS - 1 个文件行。
        assert!(view.entries.len() < HASH_DUP_MAX_ROWS);
        assert!(view.truncated);
        assert!(hash_dup_summary(&view).contains("仅显示前"));
    }

    fn dup_entry(group: usize, name: &str, bytes: u64, mtime: f64) -> HashDupEntry {
        HashDupEntry {
            full: PathBuf::from(format!("C:\\root\\g{group}\\{name}")),
            rel: name.to_string(),
            group,
            bytes: Some(bytes),
            mtime,
        }
    }

    #[test]
    fn selection_keeps_newest_in_each_group() {
        let entries = vec![
            dup_entry(0, "a.txt", 10, 100.0),
            dup_entry(0, "very-long-name-b.txt", 10, 300.0),
            dup_entry(1, "c.txt", 20, 50.0),
            dup_entry(1, "d.txt", 20, 400.0),
        ];
        let selected = hash_dup_selection_after(&entries, &HashSet::new(), 4, 0);
        assert_eq!(selected.len(), 2);
        assert!(selected.contains("c:\\root\\g0\\a.txt"));
        assert!(selected.contains("c:\\root\\g1\\c.txt"));
        assert!(!selected.contains("c:\\root\\g0\\very-long-name-b.txt"));
        assert!(!selected.contains("c:\\root\\g1\\d.txt"));
    }

    #[test]
    fn selection_keeps_oldest_and_longest_path_rules() {
        let entries = vec![
            dup_entry(0, "short.txt", 10, 100.0),
            dup_entry(0, "much-longer-name.txt", 10, 200.0),
        ];
        // 除最旧外全选：留下 mtime 更小的 short.txt
        let oldest = hash_dup_selection_after(&entries, &HashSet::new(), 5, 0);
        assert!(!oldest.contains("c:\\root\\g0\\short.txt"));
        assert!(oldest.contains("c:\\root\\g0\\much-longer-name.txt"));

        // 除最长路径外全选：留下路径更长的 much-longer-name.txt
        let longest = hash_dup_selection_after(&entries, &HashSet::new(), 0, 0);
        assert!(longest.contains("c:\\root\\g0\\short.txt"));
        assert!(!longest.contains("c:\\root\\g0\\much-longer-name.txt"));
    }

    #[test]
    fn selection_invert_group_only_touches_that_group() {
        let entries = vec![
            dup_entry(0, "a.txt", 10, 100.0),
            dup_entry(0, "b.txt", 10, 200.0),
            dup_entry(1, "c.txt", 10, 300.0),
            dup_entry(1, "d.txt", 10, 400.0),
        ];
        let mut current = HashSet::new();
        current.insert("c:\\root\\g0\\a.txt".to_string());
        current.insert("c:\\root\\g1\\c.txt".to_string());
        let next = hash_dup_selection_after(&entries, &current, 6, 0);
        assert!(!next.contains("c:\\root\\g0\\a.txt"));
        assert!(next.contains("c:\\root\\g0\\b.txt"));
        // 第二组保持原样
        assert!(next.contains("c:\\root\\g1\\c.txt"));
        assert!(!next.contains("c:\\root\\g1\\d.txt"));
    }

    #[test]
    fn hash_sort_optional_keeps_none_last_in_both_directions() {
        let mut values = vec![Some(3u64), None, Some(1u64), Some(2u64)];
        values.sort_by(|left, right| hash_sort_optional(*left, *right, false));
        assert_eq!(values, vec![Some(1), Some(2), Some(3), None]);
        values.sort_by(|left, right| hash_sort_optional(*left, *right, true));
        assert_eq!(values, vec![Some(3), Some(2), Some(1), None]);
    }

    #[test]
    fn mirror_tree_uses_natural_directory_order_and_collapses() {
        let row = |left: &str| {
            hash_mirror_file_row(&MirrorRow {
                kind: MirrorKind::Same,
                left_rel: left.to_string(),
                right_rel: left.to_string(),
                left_sha: String::new(),
                right_sha: String::new(),
                left_size: None,
                right_size: None,
                left_mtime: None,
                right_mtime: None,
            })
        };
        let rows = vec![
            row("dir10\\10.txt"),
            row("dir2\\2.txt"),
            row("dir2\\nested\\z.txt"),
            row("root10.txt"),
            row("root2.txt"),
        ];
        let tree = build_mirror_tree(&rows);
        let mut out = Vec::new();
        flatten_mirror_tree(&tree, 0, &HashSet::new(), &mut out);
        let labels: Vec<(String, bool)> = out
            .iter()
            .map(|entry| (entry.left_name.to_string(), entry.is_dir))
            .collect();
        assert_eq!(
            labels,
            vec![
                ("dir2".to_string(), true),
                ("nested".to_string(), true),
                ("z.txt".to_string(), false),
                ("2.txt".to_string(), false),
                ("dir10".to_string(), true),
                ("10.txt".to_string(), false),
                ("root2.txt".to_string(), false),
                ("root10.txt".to_string(), false),
            ]
        );

        let collapsed = HashSet::from(["dir2".to_string()]);
        let mut out = Vec::new();
        flatten_mirror_tree(&tree, 0, &collapsed, &mut out);
        let labels: Vec<(String, bool, bool)> = out
            .iter()
            .map(|entry| (entry.left_name.to_string(), entry.is_dir, entry.expanded))
            .collect();
        assert_eq!(
            labels,
            vec![
                ("dir2".to_string(), true, false),
                ("dir10".to_string(), true, true),
                ("10.txt".to_string(), false, false),
                ("root2.txt".to_string(), false, false),
                ("root10.txt".to_string(), false, false),
            ]
        );
    }

    #[test]
    fn hash_last_scan_uses_relative_time_with_absolute_stamp() {
        let now = 1_796_200_000.0;
        assert_eq!(hash_relative_time_at(0.0, now), "—");
        assert!(hash_relative_time_at(now - 30.0, now).starts_with("刚刚（"));
        assert!(hash_relative_time_at(now - 120.0, now).starts_with("2分钟前（"));
        assert!(hash_relative_time_at(now - 7_200.0, now).starts_with("2小时前（"));
        assert!(hash_relative_time_at(now - 172_800.0, now).starts_with("2天前（"));
        assert!(hash_relative_time_at(now - 9.0 * 86_400.0, now).starts_with("1周前（"));
        assert!(hash_relative_time_at(now - 60.0 * 86_400.0, now).starts_with("2个月前（"));
        assert!(hash_relative_time_at(now - 400.0 * 86_400.0, now).starts_with("1年前（"));
    }

    #[test]
    fn dirs_only_drop_ignores_files() {
        let base = std::env::temp_dir().join("ft_filter_items_test");
        let dir = base.join("folder");
        let file = base.join("file.txt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, b"x").unwrap();
        let (kept, ignored) = filter_item_paths(vec![dir.clone(), file], true);
        assert_eq!(kept, vec![dir]);
        assert_eq!(ignored, 1);
        let (kept_all, ignored_all) = filter_item_paths(vec![PathBuf::from(&base)], false);
        assert_eq!(kept_all.len(), 1);
        assert_eq!(ignored_all, 0);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn dialog_message_breaks_long_paths_without_losing_text() {
        let raw = "将删除【C:\\Users\\Admin\\AppData\\Local\\Temp\\超长中文路径名称\\子目录】下所有空文件夹。\n确认继续？";
        let wrapped = wrap_dialog_message(raw, 12);
        assert!(wrapped.lines().count() >= 4);
        assert!(wrapped.lines().all(|line| line.chars().count() <= 12));
        let compact: String = wrapped.chars().filter(|ch| *ch != '\n').collect();
        assert!(compact.contains("确认继续？"));
        assert!(compact.contains("AppData"));
    }

    #[test]
    fn dialog_message_breaks_at_path_separators() {
        let raw = r"上级库: C:\Users\Admin\AppData\Local\Temp\ft-merge-parent\filehash.db";
        let wrapped = wrap_dialog_message(raw, 42);
        assert!(wrapped.lines().all(|line| line.chars().count() <= 42));
        assert!(wrapped.contains("ft-merge-parent"));
        assert!(!wrapped.contains("ft-merge\n"));
        assert!(!wrapped.lines().any(|line| line.ends_with("C:\\")));
        assert_eq!(
            wrapped.chars().filter(|ch| *ch != '\n').collect::<String>(),
            raw
        );
    }

    #[test]
    fn hash_plain_path_restores_unc_paths() {
        assert_eq!(
            hash_plain_path(Path::new(
                r"\\?\UNC\192.168.100.5\海量3\摄影归档-2025\a3-2025"
            )),
            PathBuf::from(r"\\192.168.100.5\海量3\摄影归档-2025\a3-2025")
        );
        assert_eq!(
            hash_plain_path(Path::new(r"\??\UNC\192.168.100.5\海量3")),
            PathBuf::from(r"\\192.168.100.5\海量3")
        );
        assert_eq!(
            hash_plain_path(Path::new(r"U:\摄影归档-2025\a3-2025")),
            PathBuf::from(r"U:\摄影归档-2025\a3-2025")
        );
        assert_eq!(
            hash_plain_path(Path::new(r"\\?\D:\code\fileTools")),
            PathBuf::from(r"D:\code\fileTools")
        );
        assert_eq!(
            hash_plain_path(Path::new(r"\\?\Volume{abc}\dir")),
            PathBuf::from(r"\\?\Volume{abc}\dir")
        );
    }

    #[test]
    fn hash_repair_stored_path_fixes_legacy_unc_entries() {
        assert_eq!(
            hash_repair_stored_path(Path::new(r"UNC\192.168.100.5\海量3\摄影归档-2025")),
            PathBuf::from(r"\\192.168.100.5\海量3\摄影归档-2025")
        );
        assert_eq!(
            hash_repair_stored_path(Path::new(r"D:\code\fileTools")),
            PathBuf::from(r"D:\code\fileTools")
        );
    }
}




