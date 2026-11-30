#![windows_subsystem = "windows"]

mod archives;
mod cli;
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

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use grouping::{GroupMode, Options, SortKey};
use rename_tools::{SeqMode, TrimMode, TrimOptions};
use slint::{Model, ModelRc, VecModel};

slint::include_modules!();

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
    /// ⑥⑦ 列表模式已生成预览，确认后执行
    ItemPlan(ItemMode),
    /// ⑨ 磁盘空间不足时确认后合并
    MergeRun(Box<MergeRun>),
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
fn wrap_dialog_message(message: &str, limit: usize) -> String {
    let chars: Vec<char> = message.chars().collect();
    let mut out = String::with_capacity(message.len() + 16);
    let mut line = 0usize;
    for (index, ch) in chars.iter().enumerate() {
        out.push(*ch);
        if *ch == '\n' {
            line = 0;
            continue;
        }
        line += 1;
        if line >= limit && index + 1 < chars.len() && chars[index + 1] != '\n' {
            out.push('\n');
            line = 0;
        }
    }
    out
}

fn post_dialog(kind: DialogKind, title: &str, message: &str, show_cancel: bool, primary: &str) {
    let Some(weak) = ui_slot().lock().unwrap().clone() else { return; };
    let title = title.to_string();
    let message = wrap_dialog_message(message, 32);
    let primary = primary.to_string();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_dialog_kind(kind as i32);
            ui.set_dialog_title(title.into());
            ui.set_dialog_message(message.into());
            ui.set_dialog_show_cancel(show_cancel);
            ui.set_dialog_primary_label(primary.into());
            ui.set_dialog_cancel_label("取消".into());
            ui.set_dialog_open(true);
        }
    });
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
                            new: rename::relative_display(&plan.root, &item.new).into(),
                        })
                        .collect();
                    ui.set_rename_old_width(rename_rows_width(&rows, false));
                    ui.set_rename_new_width(rename_rows_width(&rows, true));
                    ui.set_rename_rows(ModelRc::new(VecModel::from(rows)));
                    ui.set_rename_long_paths(if plan.long_paths.is_empty() {
                        "无超长路径文件".into()
                    } else {
                        plan.long_paths.iter().take(200).cloned().collect::<Vec<_>>().join("\n").into()
                    });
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
        let (success, failed, errors) = rename::apply(&plan, |_| {});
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
                ui.set_rename_long_paths("无超长路径文件".into());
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
    let worker = weak.clone();
    std::thread::spawn(move || {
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
    std::thread::spawn(move || {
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

fn apply_tool_defaults(ui: &AppWindow, page: i32) {
    ui.set_tool_output("".into());
    ui.set_tool_text("".into());
    ui.set_tool_text2("".into());
    ui.set_tool_number(0);
    ui.set_tool_select(0);
    ui.set_tool_check1(false);
    ui.set_tool_check2(false);
    ui.set_tool_check3(false);
    ui.set_tool_check4(false);
    ui.set_tool_check5(false);
    ui.set_tool_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    ui.set_tool_status("设置路径与参数后点击开始。".into());
    match page {
        4 => {
            ui.set_tool_check1(true);
            ui.set_tool_check2(true);
            ui.set_tool_check3(true);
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
            ui.set_tool_check2(true);
            ui.set_tool_check3(true);
        }
        8 => {
            ui.set_tool_check1(true);
            // v2.12：默认跳过 5 分钟以上的片段
            ui.set_tool_check4(true);
        }
        9 => {
            ui.set_tool_text("mp4 mkv mov avi ts flv wmv webm m4v".into());
        }
        10 => {
            ui.set_tool_text(
                "ts flv mp4 mkv mov m4v avi wmv webm mpg mpeg m2ts mts f4v 3gp rmvb rm asf vob"
                    .into(),
            );
            ui.set_tool_number(4);
            ui.set_tool_check1(true);
            ui.set_tool_check2(true);
        }
        11 => {
            ui.set_tool_text("mp4 mkv mov avi ts flv wmv webm m4v".into());
            ui.set_tool_text2("srt ass ssa sub".into());
        }
        12 => {
            ui.set_tool_number(100);
            ui.set_tool_check1(true);
        }
        13 => {
            ui.set_tool_number(100);
            ui.set_tool_check1(true);
            ui.set_tool_check2(true);
        }
        14 => {
            ui.set_tool_text("记录".into());
            ui.set_tool_check1(true);
            ui.set_tool_check2(true);
            ui.set_tool_check3(true);
        }
        15 => {
            ui.set_tool_text("C:/Windows/Fonts/simhei.ttf".into());
            ui.set_tool_text2("50".into());
            ui.set_tool_number(16);
        }
        16 => {
            ui.set_tool_text(".txt".into());
        }
        18 => {
            ui.set_tool_text("加密".into());
            ui.set_tool_text2("zip rar 7z".into());
        }
        19 => {
            ui.set_tool_number(8);
            ui.set_tool_text("5".into());
        }
        20 => {
            ui.set_tool_select(1);
            ui.set_tool_number(100);
            ui.set_tool_check1(true);
        }
        21 => {
            ui.set_tool_number(16);
            ui.set_tool_check1(true);
        }
        _ => {}
    }
}

fn is_migrated(page: usize) -> bool {
    matches!(page, 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15 | 16 | 17 | 18 | 19 | 20 | 21)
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
    let Some(source) = raw_path(&raw) else {
        show_error("请填写有效的源目录！");
        return;
    };
    // ⑳ 备份/恢复的输入是一个文件，其余页面都要求目录。
    if page == 19 {
        if !source.is_file() {
            show_error("请填写要备份 / 恢复的文件路径（.rsmeta 或 .rs.NNN）。");
            return;
        }
    } else if !source.is_dir() {
        show_error("请填写有效的源目录！");
        return;
    }

    if page == 5 || page == 6 {
        start_rename_plan(weak, page, source);
        return;
    }

    let output = raw_path(&ui.get_tool_output().to_string());
    if page == 21 && output.is_none() {
        show_error("请填写目标目录！");
        return;
    }
    if matches!(page, 10 | 15) && output.is_none() {
        show_error("请填写输出目录！");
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
        text2: ui.get_tool_text2().to_string(),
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

// ===== ⑥ 序号重命名 / ⑦ 文件名处理：文件列表模式 =====

static SEQ_ITEMS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
static EDIT_ITEMS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
static SEQ_PLAN: OnceLock<Mutex<Option<rename_tools::Plan>>> = OnceLock::new();
static EDIT_PLAN: OnceLock<Mutex<Option<rename_tools::Plan>>> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemMode {
    Seq,
    Edit,
}

fn seq_items() -> &'static Mutex<Vec<PathBuf>> {
    SEQ_ITEMS.get_or_init(|| Mutex::new(Vec::new()))
}

fn edit_items() -> &'static Mutex<Vec<PathBuf>> {
    EDIT_ITEMS.get_or_init(|| Mutex::new(Vec::new()))
}

fn seq_plan_slot() -> &'static Mutex<Option<rename_tools::Plan>> {
    SEQ_PLAN.get_or_init(|| Mutex::new(None))
}

fn edit_plan_slot() -> &'static Mutex<Option<rename_tools::Plan>> {
    EDIT_PLAN.get_or_init(|| Mutex::new(None))
}

fn item_store(mode: ItemMode) -> &'static Mutex<Vec<PathBuf>> {
    match mode {
        ItemMode::Seq => seq_items(),
        ItemMode::Edit => edit_items(),
    }
}

fn item_plan_slot(mode: ItemMode) -> &'static Mutex<Option<rename_tools::Plan>> {
    match mode {
        ItemMode::Seq => seq_plan_slot(),
        ItemMode::Edit => edit_plan_slot(),
    }
}

fn empty_rows() -> ModelRc<RenameRow> {
    ModelRc::new(VecModel::from(Vec::<RenameRow>::new()))
}

fn empty_logs() -> ModelRc<LogLine> {
    ModelRc::new(VecModel::from(Vec::<LogLine>::new()))
}

fn push_item_log(
    weak: &slint::Weak<AppWindow>,
    mode: ItemMode,
    message: impl Into<slint::SharedString>,
    level: i32,
) {
    let weak = weak.clone();
    let time = chrono::Local::now().format("%H:%M:%S").to_string();
    let message = message.into();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return; };
        let mut lines: Vec<LogLine> = match mode {
            ItemMode::Seq => ui.get_seq_logs().iter().collect(),
            ItemMode::Edit => ui.get_edit_logs().iter().collect(),
        };
        lines.push(LogLine {
            time: time.into(),
            message,
            level,
        });
        if lines.len() > 300 {
            lines.drain(0..lines.len() - 300);
        }
        let model = ModelRc::new(VecModel::from(lines));
        match mode {
            ItemMode::Seq => ui.set_seq_logs(model),
            ItemMode::Edit => ui.set_edit_logs(model),
        }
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
        2 => TrimMode::Add,
        3 => TrimMode::Replace,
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
            ItemMode::Edit,
            if trim_mode == TrimMode::Add {
                "请填写要添加的文字。"
            } else {
                "请填写要查找的文字。"
            },
        );
        return None;
    }
    let options = TrimOptions {
        start: ui.get_edit_start().max(1) as i64,
        count: ui.get_edit_count().max(0) as usize,
        from_end: ui.get_edit_from_end(),
        include_ext: ui.get_edit_include_ext(),
        add_at_end: ui.get_edit_add_at_end(),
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
            new: change.new.to_string_lossy().to_string().into(),
        })
        .collect()
}

fn set_item_status(ui: &AppWindow, mode: ItemMode, text: impl Into<slint::SharedString>) {
    match mode {
        ItemMode::Seq => ui.set_seq_status(text.into()),
        ItemMode::Edit => ui.set_edit_status(text.into()),
    }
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

fn add_item_paths(weak: &slint::Weak<AppWindow>, paths: Vec<PathBuf>, mode: ItemMode) {
    if paths.is_empty() {
        return;
    }
    let dirs_only = weak
        .upgrade()
        .map(|ui| match mode {
            ItemMode::Seq => ui.get_seq_dirs_only(),
            ItemMode::Edit => ui.get_edit_dirs_only(),
        })
        .unwrap_or(false);
    let (paths, ignored_files) = filter_item_paths(paths, dirs_only);
    let mut added = 0usize;
    let total = {
        let mut items = item_store(mode).lock().unwrap();
        for path in paths {
            if !items.contains(&path) {
                items.push(path);
                added += 1;
            }
        }
        items.sort_by(|a, b| fsops::natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
        items.len()
    };
    *item_plan_slot(mode).lock().unwrap() = None;
    let Some(ui) = weak.upgrade() else { return; };
    match mode {
        ItemMode::Seq => {
            ui.set_seq_count(total as i32);
            ui.set_seq_rows(empty_rows());
        }
        ItemMode::Edit => {
            ui.set_edit_total(total as i32);
            ui.set_edit_rows(empty_rows());
        }
    }
    let ignored_note = if ignored_files > 0 {
        format!("；已忽略 {ignored_files} 个文件（仅处理文件夹）")
    } else {
        String::new()
    };
    set_item_status(
        &ui,
        mode,
        format!("已添加 {added} 项，共 {total} 项{ignored_note}；点击“预览”生成改名清单。"),
    );
    push_item_log(
        weak,
        mode,
        format!("添加 {added} 项（列表共 {total} 项）{ignored_note}"),
        0,
    );
}

fn clear_item_paths(weak: &slint::Weak<AppWindow>, mode: ItemMode) {
    item_store(mode).lock().unwrap().clear();
    *item_plan_slot(mode).lock().unwrap() = None;
    let Some(ui) = weak.upgrade() else { return; };
    match mode {
        ItemMode::Seq => {
            ui.set_seq_count(0);
            ui.set_seq_rows(empty_rows());
            ui.set_seq_list_width(0.0);
            ui.set_seq_logs(empty_logs());
        }
        ItemMode::Edit => {
            ui.set_edit_total(0);
            ui.set_edit_rows(empty_rows());
            ui.set_edit_list_width(0.0);
            ui.set_edit_logs(empty_logs());
        }
    }
    set_item_status(&ui, mode, "已清空列表，重新添加文件或文件夹。");
}

fn item_dirs_mode(weak: &slint::Weak<AppWindow>, mode: ItemMode, dirs_only: bool) {
    let Some(ui) = weak.upgrade() else { return; };
    match mode {
        ItemMode::Seq => ui.set_seq_dirs_only(dirs_only),
        ItemMode::Edit => ui.set_edit_dirs_only(dirs_only),
    }
    *item_plan_slot(mode).lock().unwrap() = None;
    let total = {
        let mut items = item_store(mode).lock().unwrap();
        if dirs_only {
            items.retain(|path| path.is_dir());
        }
        items.len()
    };
    match mode {
        ItemMode::Seq => {
            ui.set_seq_count(total as i32);
            ui.set_seq_rows(empty_rows());
            ui.set_seq_list_width(0.0);
        }
        ItemMode::Edit => {
            ui.set_edit_total(total as i32);
            ui.set_edit_rows(empty_rows());
            ui.set_edit_list_width(0.0);
        }
    }
    set_item_status(
        &ui,
        mode,
        if dirs_only {
            "已切换为“仅处理文件夹”：拖入的文件会被忽略，只处理文件夹本身及其直接子文件夹。"
        } else {
            "已切换为“处理全部项目”：文件与文件夹都参与。"
        },
    );
}

fn preview_items(weak: &slint::Weak<AppWindow>, mode: ItemMode) {
    let Some(ui) = weak.upgrade() else { return; };
    let running = match mode {
        ItemMode::Seq => ui.get_seq_running(),
        ItemMode::Edit => ui.get_edit_running(),
    };
    if running {
        return;
    }
    let raw = item_store(mode).lock().unwrap().clone();
    if raw.is_empty() {
        set_item_status(&ui, mode, "请先添加文件或文件夹。");
        return;
    }
    let dirs_only = match mode {
        ItemMode::Seq => ui.get_seq_dirs_only(),
        ItemMode::Edit => ui.get_edit_dirs_only(),
    };
    let recursive = match mode {
        ItemMode::Seq => ui.get_seq_recursive(),
        ItemMode::Edit => ui.get_edit_recursive(),
    };

    let job = match mode {
        ItemMode::Seq => {
            let seq_mode = if ui.get_seq_mode() == 1 {
                SeqMode::Prefix
            } else {
                SeqMode::All
            };
            let width = ui.get_seq_width().clamp(1, 10) as usize;
            let start = ui.get_seq_start().max(1) as i64;
            Some((seq_mode, width, start, TrimMode::Delete, TrimOptions::default()))
        }
        ItemMode::Edit => edit_job(&ui),
    };
    let Some((seq_mode, width, start, trim_mode, options)) = job else {
        return;
    };

    match mode {
        ItemMode::Seq => ui.set_seq_running(true),
        ItemMode::Edit => ui.set_edit_running(true),
    }
    set_item_status(&ui, mode, "正在生成预览，请稍候…");

    let worker = weak.clone();
    std::thread::spawn(move || {
        let items = if dirs_only {
            rename_tools::collect_dirs(&raw)
        } else {
            rename_tools::collect_files(&raw, recursive)
        };
        let plan = match mode {
            ItemMode::Seq => rename_tools::plan_seq_items(&items, seq_mode, width, start),
            ItemMode::Edit => rename_tools::plan_trim_items(&items, trim_mode, &options),
        };
        let rows = item_rows(&plan, 5000);
        let list_width = rename_rows_width(&rows, false).max(rename_rows_width(&rows, true));
        let count = plan.changes.len();
        let skipped = plan.skipped.len();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = worker.upgrade() else { return; };
            match mode {
                ItemMode::Seq => {
                    ui.set_seq_running(false);
                    ui.set_seq_list_width(list_width);
                    ui.set_seq_rows(ModelRc::new(VecModel::from(rows)));
                }
                ItemMode::Edit => {
                    ui.set_edit_running(false);
                    ui.set_edit_list_width(list_width);
                    ui.set_edit_rows(ModelRc::new(VecModel::from(rows)));
                }
            }
            *item_plan_slot(mode).lock().unwrap() = Some(plan);
            set_item_status(
                &ui,
                mode,
                format!("预览完成：待改名 {count} 个，跳过 {skipped} 个；确认后执行。"),
            );
        });
    });
}

fn request_item_execute(weak: &slint::Weak<AppWindow>, mode: ItemMode) {
    let Some(ui) = weak.upgrade() else { return; };
    let stats = item_plan_slot(mode)
        .lock()
        .unwrap()
        .as_ref()
        .map(|plan| (plan.changes.len(), plan.skipped.len()));
    let Some((count, skipped)) = stats else {
        set_item_status(&ui, mode, "请先预览，确认清单后再执行。");
        return;
    };
    if count == 0 {
        set_item_status(&ui, mode, "没有需要处理的项。");
        return;
    }
    let message = format!(
        "待改名 {count} 个，跳过 {skipped} 个。\n\n操作不可自动恢复，建议先备份。"
    );
    *pending_slot().lock().unwrap() = Some(PendingAction::ItemPlan(mode));
    post_dialog(DialogKind::Confirm, "确认执行重命名", &message, true, "确认执行");
}

fn run_item_plan(weak: &slint::Weak<AppWindow>, mode: ItemMode) {
    let plan = item_plan_slot(mode).lock().unwrap().take();
    let Some(plan) = plan else {
        if let Some(ui) = weak.upgrade() {
            set_item_status(&ui, mode, "请先预览，确认清单后再执行。");
        }
        return;
    };
    if plan.changes.is_empty() {
        if let Some(ui) = weak.upgrade() {
            set_item_status(&ui, mode, "没有需要处理的项。");
        }
        return;
    }
    let Some(ui) = weak.upgrade() else { return; };
    match mode {
        ItemMode::Seq => ui.set_seq_running(true),
        ItemMode::Edit => ui.set_edit_running(true),
    }
    set_item_status(&ui, mode, "正在执行重命名，请稍候…");
    drop(ui);

    let worker = weak.clone();
    std::thread::spawn(move || {
        let logger = worker.clone();
        let mut log = move |message: String| push_item_log(&logger, mode, message, 0);
        let result = fsops::apply_two_phase(&plan.changes, &mut log);
        let status = format!(
            "完成：成功 {} 个，失败 {} 个，跳过 {} 个",
            result.success, result.failed, result.skipped
        );
        item_store(mode).lock().unwrap().clear();
        let worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker.upgrade() {
                match mode {
                    ItemMode::Seq => {
                        ui.set_seq_running(false);
                        ui.set_seq_rows(empty_rows());
                        ui.set_seq_count(0);
                    }
                    ItemMode::Edit => {
                        ui.set_edit_running(false);
                        ui.set_edit_rows(empty_rows());
                        ui.set_edit_total(0);
                    }
                }
                set_item_status(&ui, mode, status.clone());
                show_info("执行完成", &status);
            }
        });
    });
}

fn begin_tool(weak: &slint::Weak<AppWindow>, request: ToolRequest) {
    let Some(ui) = weak.upgrade() else { return; };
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

    let worker = weak.clone();
    std::thread::spawn(move || {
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
            },
            &log,
        );
        let succeeded = result.is_ok();
        let status = match &result {
            Ok(message) => message.clone(),
            Err(message) => {
                push_tool_log(&worker, format!("处理失败：{message}"), 2);
                format!("处理失败：{message}")
            }
        };
        let worker = worker.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = worker.upgrade() {
                ui.set_tool_status(status.clone().into());
                ui.set_tool_running(false);
                if succeeded {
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
            lines.push(LogLine {
                time: time.into(),
                message,
                level,
            });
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
            lines.push(LogLine {
                time: time.into(),
                message,
                level,
            });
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
            lines.push(LogLine {
                time: time.into(),
                message,
                level,
            });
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
    let weak = weak.clone();
    let time = chrono::Local::now().format("%H:%M:%S").to_string();
    let message = message.into();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let mut lines: Vec<LogLine> = ui.get_tool_logs().iter().collect();
            lines.push(LogLine {
                time: time.into(),
                message,
                level,
            });
            if lines.len() > 2000 {
                lines.drain(0..lines.len() - 2000);
            }
            ui.set_tool_logs(ModelRc::new(VecModel::from(lines)));
        }
    });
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

    let worker = weak.clone();
    std::thread::spawn(move || {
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

// ===== ⑨ 视频合并：扫描分组 / 逐组勾选 / 执行 =====

#[derive(Clone, Copy)]
enum MergeRowRef {
    Group(usize),
    Item(usize, usize),
}

static MERGE_PLAN: OnceLock<Mutex<Option<video_merge::Plan>>> = OnceLock::new();
static MERGE_REFS: OnceLock<Mutex<Vec<MergeRowRef>>> = OnceLock::new();
static MERGE_KEY: OnceLock<Mutex<String>> = OnceLock::new();

fn merge_plan() -> &'static Mutex<Option<video_merge::Plan>> {
    MERGE_PLAN.get_or_init(|| Mutex::new(None))
}

fn merge_refs() -> &'static Mutex<Vec<MergeRowRef>> {
    MERGE_REFS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 扫描参数指纹：源目录 / 输出目录 / 是否递归变了就必须重扫。
fn merge_key() -> &'static Mutex<String> {
    MERGE_KEY.get_or_init(|| Mutex::new(String::new()))
}

static MERGE_PARAM_KEY: OnceLock<Mutex<String>> = OnceLock::new();

/// 只看「路径类」参数：只变选项时保留用户勾选，只变路径才从头来。
fn merge_param_key() -> &'static Mutex<String> {
    MERGE_PARAM_KEY.get_or_init(|| Mutex::new(String::new()))
}

fn vm_options(ui: &AppWindow) -> Result<video_merge::Options, String> {
    let raw = ui.get_vm_source().to_string();
    let Some(source) = raw_path(&raw) else {
        return Err("请填写有效的源目录！".into());
    };
    if !source.is_dir() {
        return Err("请填写有效的源目录！".into());
    }
    Ok(video_merge::Options {
        source,
        output: raw_path(&ui.get_vm_output().to_string()).unwrap_or_default(),
        recursive: ui.get_vm_recursive(),
        move_sources: ui.get_vm_move(),
        dry_run: false,
        skip_long: ui.get_vm_skip_long(),
        single_default: ui.get_vm_single(),
        bookmarks: ui.get_vm_bookmarks(),
        move_dir: raw_path(&ui.get_vm_move_dir().to_string()),
    })
}

fn vm_fingerprint(options: &video_merge::Options) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        options.source.display(),
        options.output.display(),
        options.recursive,
        options.skip_long,
        options.single_default
    )
}

/// 只有路径 / 递归变化才需要丢弃旧勾选。
fn vm_param_key(options: &video_merge::Options) -> String {
    format!(
        "{}|{}|{}",
        options.source.display(),
        options.output.display(),
        options.recursive
    )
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
            let mut lines: Vec<LogLine> = ui.get_vm_logs().iter().collect();
            lines.push(LogLine {
                time: time.into(),
                message,
                level,
            });
            if lines.len() > 2000 {
                lines.drain(0..lines.len() - 2000);
            }
            ui.set_vm_logs(ModelRc::new(VecModel::from(lines)));
        }
    });
}

/// 把计划铺成「组行 + 片段行」的平列表格，同时记下每行的映射。
fn vm_refresh(ui: &AppWindow, plan: &video_merge::Plan) {
    let mut rows: Vec<MergeRow> = Vec::new();
    let mut refs: Vec<MergeRowRef> = Vec::new();
    for (group_index, group) in plan.groups.iter().enumerate() {
        let all_long = group.items.iter().all(|item| item.too_long);
        let mut meta = group.label.clone();
        if all_long {
            meta.push_str(" · 均超 5 分钟，不参与合并");
        }
        rows.push(MergeRow {
            kind: 0,
            checked: group.merge,
            muted: all_long,
            title: format!(
                "组{} · {} 个片段（已选 {}）",
                group_index + 1,
                group.items.len(),
                group.included_count()
            )
            .into(),
            meta: meta.into(),
        });
        refs.push(MergeRowRef::Group(group_index));
        for (item_index, item) in group.items.iter().enumerate() {
            let name = item
                .path
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_else(|| item.path.display().to_string());
            let mut meta = format!(
                "{} · {}",
                video_merge::format_duration(item.duration),
                video_merge::format_size(item.size)
            );
            if item.too_long {
                meta.push_str(" · 超 5 分钟，已跳过");
            }
            rows.push(MergeRow {
                kind: 1,
                checked: item.include,
                muted: item.too_long,
                title: name.into(),
                meta: meta.into(),
            });
            refs.push(MergeRowRef::Item(group_index, item_index));
        }
    }
    ui.set_vm_rows(ModelRc::new(VecModel::from(rows)));
    *merge_refs().lock().unwrap() = refs;
    let summary = if plan.groups.is_empty() {
        "未找到可合并的视频".to_string()
    } else {
        let checked = plan.groups.iter().filter(|group| group.merge).count();
        let included: usize = plan.groups.iter().map(|group| group.included_count()).sum();
        format!(
            "共 {} 组 · 勾选 {} 组 · 参与 {} 段",
            plan.groups.len(),
            checked,
            included
        )
    };
    ui.set_vm_summary(summary.into());
    ui.set_vm_has_plan(!plan.groups.is_empty());
}

/// 扫描分组；`then_run` 为真时扫描完直接按默认勾选执行。
fn vm_scan(weak: &slint::Weak<AppWindow>, then_run: bool) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_vm_running() {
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
    let param_key = vm_param_key(&options);
    // 只变选项（跳过 5 分钟 / 单文件组）时保留用户的组勾选。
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

    ui.set_vm_running(true);
    ui.set_vm_status(
        if then_run {
            "正在扫描分组…"
        } else {
            "正在读取视频参数…"
        }
        .into(),
    );
    ui.set_vm_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));

    let worker = weak.clone();
    std::thread::spawn(move || {
        let logger = worker.clone();
        let mut log =
            move |message: String, level: u8| vm_push_log(&logger, message, i32::from(level));
        let planned = video_merge::plan(&options, &prefs, prev.as_ref(), &mut log);

        let plan = match planned {
            Ok(plan) => plan,
            Err(message) => {
                vm_push_log(&worker, format!("扫描失败：{message}"), 2);
                let worker = worker.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = worker.upgrade() {
                        ui.set_vm_running(false);
                        ui.set_vm_status(format!("扫描失败：{message}").into());
                        show_error(&message);
                    }
                });
                return;
            }
        };

        if !then_run {
            let plan_for_ui = plan.clone();
            let worker_ui = worker.clone();
            let key_ui = key.clone();
            let param_ui = param_key.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = worker_ui.upgrade() {
                    *merge_key().lock().unwrap() = key_ui;
                    *merge_param_key().lock().unwrap() = param_ui;
                    *merge_plan().lock().unwrap() = Some(plan_for_ui.clone());
                    vm_refresh(&ui, &plan_for_ui);
                    ui.set_vm_running(false);
                    let status = if plan_for_ui.groups.is_empty() {
                        "未找到可合并的视频。".to_string()
                    } else {
                        format!(
                            "扫描完成：{} 组，已勾选 {} 组。",
                            plan_for_ui.groups.len(),
                            plan_for_ui.runnable_groups()
                        )
                    };
                    ui.set_vm_status(status.into());
                }
            });
            return;
        }

        if plan.groups.is_empty() {
            let message = if plan.skipped_long > 0 {
                format!(
                    "{} 个片段都超过 5 分钟，已按选项全部跳过。",
                    plan.skipped_long
                )
            } else {
                "未找到可合并的视频。".to_string()
            };
            let worker_ui = worker.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = worker_ui.upgrade() {
                    ui.set_vm_running(false);
                    ui.set_vm_status(message.clone().into());
                    show_info("完成", &message);
                }
            });
            return;
        }
        if plan.runnable_groups() == 0 {
            let plan_for_ui = plan.clone();
            let worker_ui = worker.clone();
            let key_ui = key.clone();
            let param_ui = param_key.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = worker_ui.upgrade() {
                    *merge_key().lock().unwrap() = key_ui;
                    *merge_param_key().lock().unwrap() = param_ui;
                    *merge_plan().lock().unwrap() = Some(plan_for_ui.clone());
                    vm_refresh(&ui, &plan_for_ui);
                    ui.set_vm_running(false);
                    ui.set_vm_status("没有选中任何要合并的分组。".into());
                    show_warning(
                        "没有选中任何要合并的分组。\n单文件组需要勾选「单文件组也单独输出」。",
                    );
                }
            });
            return;
        }

        vm_execute_plan(worker.clone(), plan, options, key, param_key);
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
    let logger = worker.clone();
    let mut log =
        move |message: String, level: u8| vm_push_log(&logger, message, i32::from(level));
    let moved = options.move_sources;
    let result = video_merge::execute(&plan, &options, &mut log);
    let plan_after = if moved { None } else { Some(plan) };
    let worker_ui = worker.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = worker_ui.upgrade() else { return; };
        if let Some(plan) = &plan_after {
            *merge_key().lock().unwrap() = key;
            *merge_param_key().lock().unwrap() = param_key;
            *merge_plan().lock().unwrap() = Some(plan.clone());
            vm_refresh(&ui, plan);
        } else {
            // 源文件已搬走，旧计划作废
            merge_plan().lock().unwrap().take();
            ui.set_vm_rows(ModelRc::new(VecModel::from(Vec::<MergeRow>::new())));
            ui.set_vm_has_plan(false);
            ui.set_vm_summary("源视频已移动，请重新扫描分组。".into());
        }
        ui.set_vm_running(false);
        match result {
            Ok(summary) => {
                let mut status = format!(
                    "完成：{} 组，生成 {} 个文件（单文件 {}），失败 {} 个",
                    summary.groups, summary.merged, summary.singles, summary.failed
                );
                if summary.retried > 0 {
                    status.push_str(&format!(" · 重整重试 {} 组", summary.retried));
                }
                if summary.moved > 0 {
                    status.push_str(&format!(" · 移动源文件 {}", summary.moved));
                }
                if summary.move_failed > 0 {
                    status.push_str(&format!(" · 移动失败 {}", summary.move_failed));
                }
                ui.set_vm_status(status.clone().into());
                if summary.failed > 0 {
                    show_warning(&format!("{status}\n有失败项，详情见日志。"));
                } else {
                    show_info("完成", &format!("{status}\n详情见日志。"));
                }
            }
            Err(message) => {
                ui.set_vm_status(format!("合并失败：{message}").into());
                show_error(&message);
            }
        }
    });
}

/// 开始合并：参数没变就直接执行当前勾选，变了先重扫。
fn vm_start(weak: &slint::Weak<AppWindow>) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_vm_running() {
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

fn vm_toggle(weak: &slint::Weak<AppWindow>, index: usize) {
    let Some(ui) = weak.upgrade() else { return; };
    if ui.get_vm_running() {
        return;
    }
    let Some(row) = merge_refs().lock().unwrap().get(index).copied() else {
        return;
    };
    let mut guard = merge_plan().lock().unwrap();
    let Some(plan) = guard.as_mut() else { return; };
    let changed = match row {
        MergeRowRef::Group(group) => plan.toggle_group(group),
        MergeRowRef::Item(group, item) => plan.toggle_item(group, item),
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

#[derive(Clone, Copy)]
struct WindowState {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

fn window_state_path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)))?;
    Some(base.join("FileToolboxRust").join("window.json"))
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

fn main() -> Result<(), slint::PlatformError> {
    // 差分测试入口：--cli 时不初始化窗口，直接跑工具函数。
    let argv: Vec<String> = std::env::args().skip(1).collect();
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
    ui.set_ffmpeg_ready(ffmpeg_ready());
    if let Some(page) = std::env::args().find_map(|arg| arg.strip_prefix("--page=").and_then(|v| v.parse::<i32>().ok())) {
        ui.set_current_page(page.clamp(0, 21));
    }
    restore_window_state(&ui);
    {
        let close_weak = ui.as_weak();
        ui.window().on_close_requested(move || {
            if let Some(ui) = close_weak.upgrade() {
                save_window_state(current_window_state(&ui));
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
                None => {
                    ui.set_group_status("剪贴板里没有可用的文件夹路径".into());
                    push_log(&weak, "剪贴板里没有可用的文件夹路径", 0);
                }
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
                None => show_warning("剪贴板里没有可用的文件夹路径。"),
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
                ui.set_rename_long_paths("无超长路径文件".into());
                ui.set_rename_status("已清空预览。先预览，确认无误后再执行。".into());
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
                None => show_warning("剪贴板里没有可用的文件夹路径。"),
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
                None => show_warning("剪贴板里没有可用的文件夹路径。"),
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
                None => show_warning("剪贴板里没有可用的路径。"),
            }
        }
    });

    ui.on_tool_start({
        let weak = weak.clone();
        move || start_tool(&weak)
    });

    // ===== ⑨ 视频合并 =====

    ui.on_vm_browse_source({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_vm_running() {
                return;
            }
            if let Some(path) = rfd::FileDialog::new().set_title("选择视频目录").pick_folder() {
                ui.set_vm_source(path.to_string_lossy().to_string().into());
                ui.set_vm_status("已选择源目录，点「扫描分组」读取参数。".into());
            }
        }
    });

    ui.on_vm_browse_output({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_vm_running() {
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
            if ui.get_vm_running() {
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
                None => show_warning("剪贴板里没有可用的路径。"),
            }
        }
    });

    ui.on_vm_paste_source({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_vm_running() {
                return;
            }
            match clipboard_source() {
                Some(path) => {
                    ui.set_vm_source(path.to_string_lossy().to_string().into());
                    ui.set_vm_status("已粘贴源路径，点「扫描分组」读取参数。".into());
                }
                None => show_warning("剪贴板里没有可用的路径。"),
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

    ui.on_vm_toggle({
        let weak = weak.clone();
        move |index| vm_toggle(&weak, index.max(0) as usize)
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

    ui.on_tool_page_changed({
        let weak = weak.clone();
        move |page| {
            if let Some(ui) = weak.upgrade() {
                apply_tool_defaults(&ui, page);
            }
        }
    });

    // ===== ⑥ 序号重命名 =====

    ui.on_seq_add_files({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_seq_running() {
                return;
            }
            if let Some(files) = rfd::FileDialog::new().set_title("添加文件").pick_files() {
                add_item_paths(&weak, files, ItemMode::Seq);
            }
        }
    });

    ui.on_seq_add_folder({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_seq_running() {
                return;
            }
            if let Some(folders) = rfd::FileDialog::new().set_title("添加文件夹").pick_folders() {
                add_item_paths(&weak, folders, ItemMode::Seq);
            }
        }
    });

    ui.on_seq_clear({
        let weak = weak.clone();
        move || clear_item_paths(&weak, ItemMode::Seq)
    });

    ui.on_seq_preview({
        let weak = weak.clone();
        move || preview_items(&weak, ItemMode::Seq)
    });

    ui.on_seq_execute({
        let weak = weak.clone();
        move || request_item_execute(&weak, ItemMode::Seq)
    });

    ui.on_seq_dirs_mode_changed({
        let weak = weak.clone();
        move |dirs| item_dirs_mode(&weak, ItemMode::Seq, dirs)
    });

    ui.on_seq_files_dropped({
        let weak = weak.clone();
        move |paths| {
            let list: Vec<PathBuf> = paths.iter().map(|path| PathBuf::from(path.to_string())).collect();
            add_item_paths(&weak, list, ItemMode::Seq);
        }
    });

    ui.on_seq_dropped_files({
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

    // ===== ⑦ 文件名处理（序号命名 + 删除/添加/替换） =====

    ui.on_edit_add_files({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_edit_running() {
                return;
            }
            if let Some(files) = rfd::FileDialog::new().set_title("添加文件").pick_files() {
                add_item_paths(&weak, files, ItemMode::Edit);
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
                add_item_paths(&weak, folders, ItemMode::Edit);
            }
        }
    });

    ui.on_edit_clear({
        let weak = weak.clone();
        move || clear_item_paths(&weak, ItemMode::Edit)
    });

    ui.on_edit_preview({
        let weak = weak.clone();
        move || preview_items(&weak, ItemMode::Edit)
    });

    ui.on_edit_execute({
        let weak = weak.clone();
        move || request_item_execute(&weak, ItemMode::Edit)
    });

    ui.on_edit_mode_changed({
        let weak = weak.clone();
        move |_| {
            let Some(ui) = weak.upgrade() else { return; };
            *edit_plan_slot().lock().unwrap() = None;
            ui.set_edit_rows(empty_rows());
            ui.set_edit_list_width(0.0);
            set_item_status(&ui, ItemMode::Edit, "已切换处理模式，请重新预览。");
        }
    });

    ui.on_edit_dirs_mode_changed({
        let weak = weak.clone();
        move |dirs| item_dirs_mode(&weak, ItemMode::Edit, dirs)
    });

    ui.on_edit_files_dropped({
        let weak = weak.clone();
        move |paths| {
            let list: Vec<PathBuf> = paths.iter().map(|path| PathBuf::from(path.to_string())).collect();
            add_item_paths(&weak, list, ItemMode::Edit);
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

    ui.on_dialog_primary({
        let weak = weak.clone();
        move || {
            let action = pending_slot().lock().unwrap().take();
            if let Some(ui) = weak.upgrade() {
                hide_dialog(&ui);
            }
            match action {
                Some(PendingAction::Empty(source)) => begin_empty(&weak, source),
                Some(PendingAction::Tool(request)) => begin_tool(&weak, request),
                Some(PendingAction::Rename(plan)) => execute_rename_plan(&weak, plan),
                Some(PendingAction::RenameTool(plan)) => execute_tool_plan(&weak, plan),
                Some(PendingAction::ItemPlan(mode)) => run_item_plan(&weak, mode),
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
                None => {}
            }
        }
    });

    ui.on_dialog_secondary({
        let weak = weak.clone();
        let rename_plan = rename_plan.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                hide_dialog(&ui);
            }
            match pending_slot().lock().unwrap().take() {
                Some(PendingAction::Rename(plan)) => {
                    *rename_plan.lock().unwrap() = Some(plan);
                }
                Some(PendingAction::RenameTool(_)) | Some(PendingAction::Tool(_)) | Some(PendingAction::Empty(_)) | Some(PendingAction::ItemPlan(_)) | Some(PendingAction::MergeRun(_)) | None => {}
            }
        }
    });

    apply_tool_defaults(&ui, ui.get_current_page());

    ui.run()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{filter_item_paths, wrap_dialog_message};
    use std::path::PathBuf;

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
}




