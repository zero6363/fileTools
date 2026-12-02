//! 无界面 CLI：供差分测试与脚本调用，不创建 Slint 窗口。
//!
//! 用法：
//!   ft-app --cli <页码> --src <路径> [--out <路径>] [--text <s>] [--text2 <s>]
//!          [--number N] [--select N] [--check1] [--check2] [--check3]
//!          [--quiet]
//!
//! 输出（制表符分隔，机器可读）：
//!   LOG\t<0|1|2>\t<消息>
//!   RESULT\t<OK|ERR>\t<汇总>
//! 退出码：0 成功，1 失败，2 参数错误。

use std::path::{Path, PathBuf};

use crate::empty_dirs;
use crate::flatten;
use crate::grouping;
use crate::rename;
use crate::tools;
use crate::fsops;

struct Args {
    page: i64,
    source: PathBuf,
    output: Option<PathBuf>,
    text: String,
    text2: String,
    number: i64,
    select: i64,
    check1: bool,
    check2: bool,
    check3: bool,
    check4: bool,
    check5: bool,
    quiet: bool,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut page: Option<i64> = None;
    let mut source: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let (mut text, mut text2) = (String::new(), String::new());
    let (mut number, mut select) = (0i64, 0i64);
    let (mut check1, mut check2, mut check3, mut check4, mut check5) =
        (false, false, false, false, false);
    let mut quiet = false;

    let mut index = 0usize;
    while index < args.len() {
        let key = args[index].as_str();
        let mut value = || -> Result<String, String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("参数 {key} 缺少取值"))
        };
        match key {
            "--cli" | "--page" => page = Some(value()?.parse().map_err(|_| "页码必须是整数")?),
            "--src" => source = Some(PathBuf::from(value()?)),
            "--out" => output = Some(PathBuf::from(value()?)),
            "--text" => text = value()?,
            "--text2" => text2 = value()?,
            "--number" => number = value()?.parse().map_err(|_| "--number 必须是整数")?,
            "--select" => select = value()?.parse().map_err(|_| "--select 必须是整数")?,
            "--check1" => check1 = true,
            "--check2" => check2 = true,
            "--check3" => check3 = true,
            "--check4" => check4 = true,
            "--check5" => check5 = true,
            "--quiet" => quiet = true,
            other => return Err(format!("未知参数：{other}")),
        }
        index += 1;
    }

    Ok(Args {
        page: page.ok_or("缺少 --cli <页码>")?,
        source: source.ok_or("缺少 --src")?,
        output,
        text,
        text2,
        number,
        select,
        check1,
        check2,
        check3,
        check4,
        check5,
        quiet,
    })
}

pub fn has_flag(argv: &[String]) -> bool {
    argv.iter().any(|item| item == "--cli")
}

fn emit(level: u8, message: &str) {
    println!("LOG\t{level}\t{}", message.replace(['\r', '\n'], " "));
}

/// ① 分组：--select 0=按数量 1=按年月；--number 每组数量；--text 前缀；--text2 后缀；
/// --check1 按大小排序；--check2 倒序；--check3 递归子目录（默认关）。
fn page_grouping(args: &Args) -> Result<String, String> {
    let mode = if args.select == 1 {
        grouping::GroupMode::YearMonth
    } else {
        grouping::GroupMode::Count
    };
    let options = grouping::Options {
        mode,
        source: args.source.clone(),
        recursive: args.check3,
        suffix: args.text2.clone(),
        per_group: if args.number <= 0 { 50 } else { args.number as usize },
        prefix: if args.text.is_empty() {
            "Group".to_string()
        } else {
            args.text.clone()
        },
        sort: if args.check1 {
            grouping::SortKey::Size
        } else {
            grouping::SortKey::Name
        },
        descending: args.check2,
    };
    let mut log = |message: String, level: u8| emit(level, &message);
    let summary = grouping::run(options, &mut log)?;
    Ok(grouping::status_text(mode, &summary))
}

fn page_add_path(args: &Args) -> Result<String, String> {
    let plan = rename::plan(&args.source, args.check1, args.check2)?;
    if plan.items.is_empty() {
        return Ok("没有需要重命名的文件。".into());
    }
    let (done, failed, errors) = rename::apply(&plan, |message| emit(0, message));
    let mut text = format!("完成：重命名 {done} 个，失败 {failed} 个");
    if !errors.is_empty() {
        text.push_str(&format!("（{}）", errors.join("；")));
    }
    Ok(text)
}

fn page_flatten(args: &Args) -> Result<String, String> {
    let mut log = |message: String| emit(0, &message);
    let summary = flatten::run(
        &args.source,
        args.check1,
        args.check2,
        args.check3,
        &mut log,
    )?;
    Ok(format!(
        "完成：成功 {} 个，重名改名 {} 个，跳过同名 {} 个，失败 {} 个，删除空文件夹 {} 个",
        summary.moved, summary.renamed, summary.skipped, summary.failed, summary.removed_dirs
    ))
}

fn page_empty(args: &Args) -> Result<String, String> {
    let mut log = |message: String| emit(0, &message);
    let (rounds, removed) = empty_dirs::remove_empty_loop(&args.source, &mut log)?;
    Ok(format!("完成：删除 {removed} 个空文件夹（{rounds} 轮）"))
}

fn run_tool(args: &Args, page: usize) -> Result<String, String> {
    let params = tools::Params {
        page,
        source: &args.source,
        output: args.output.as_deref().map(|value| value as &Path),
        text: &args.text,
        number: args.number,
        check1: args.check1,
        check2: args.check2,
        check3: args.check3,
        check4: args.check4,
        check5: args.check5,
        select: args.select,
        text2: &args.text2,
        files: &[],
    };
    let log = |message: String, level: i32| emit(level.max(0).min(2) as u8, &message);
    if args.quiet {
        // 基准 / 脚本场景：不逐文件打印，避免 stdout 开销污染扫描耗时。
        let quiet = |_: String, _: i32| {};
        tools::run(params, &quiet)
    } else {
        tools::run(params, &log)
    }
}

pub fn run(argv: &[String]) -> i32 {
    let args = match parse(argv) {
        Ok(args) => args,
        Err(message) => {
            println!("RESULT\tERR\t{message}");
            return 2;
        }
    };

    // ① ReSoBackup 的输入是文件（或 .rsmeta），其余页面要求路径存在。
    if args.page != 20 && !fsops::path_exists(&args.source) {
        println!("RESULT\tERR\t路径不存在：{}", args.source.display());
        return 1;
    }

    // 外部（文档 / 差分脚本）用 1 起的页码；Rust 内部工具表是 0 起。
    let page = args.page - 1;
    let result = match page {
        0 => page_grouping(&args),
        1 => page_add_path(&args),
        2 => page_flatten(&args),
        3 => page_empty(&args),
        _ => run_tool(&args, page as usize),
    };

    match result {
        Ok(message) => {
            println!("RESULT\tOK\t{}", message.replace(['\r', '\n'], " "));
            0
        }
        Err(message) => {
            println!("RESULT\tERR\t{}", message.replace(['\r', '\n'], " "));
            1
        }
    }
}
