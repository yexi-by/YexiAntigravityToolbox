use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};

use antigravity_chinese::dict::Dictionary;
use antigravity_chinese::locate::{Installation, init_console, stop_running_processes};
use antigravity_chinese::patcher::{self, InstallState};

#[derive(Parser)]
#[command(
    name = "AntigravityChinese",
    version,
    about = "Antigravity App 离线简体中文静态汉化工具"
)]
struct Cli {
    /// 手动指定 Antigravity 安装目录
    #[arg(long, global = true, value_name = "DIR")]
    app_dir: Option<PathBuf>,

    /// 自定义备份数据目录（默认 %LOCALAPPDATA%\\AntigravityChinese）
    #[arg(long, global = true, value_name = "DIR")]
    data_dir: Option<PathBuf>,

    /// 指定外部词库 JSON（默认使用程序内置词库）
    #[arg(long, global = true, value_name = "FILE")]
    dict: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// 应用或刷新简体中文汉化
    Apply {
        /// 仅演练解析与匹配，不修改任何文件
        #[arg(long)]
        dry_run: bool,
        /// 跳过交互确认
        #[arg(short, long)]
        yes: bool,
        /// 自动结束正在运行的 Antigravity 进程
        #[arg(long)]
        kill: bool,
        /// 即使 Electron ASAR 校验 fuse 未开启也强制同步更新 Antigravity.exe 中的哈希
        #[arg(long)]
        force_exe_hash: bool,
    },
    /// 从原版备份恢复
    Restore {
        /// 跳过交互确认
        #[arg(short, long)]
        yes: bool,
        /// 自动结束正在运行的 Antigravity 进程
        #[arg(long)]
        kill: bool,
    },
    /// 查看当前安装与汉化状态
    Status {
        /// 以 JSON 格式输出
        #[arg(long)]
        json: bool,
    },
    /// 校验词库占位符、覆盖率与回写后 JS 语法（不改文件）
    Verify,
    /// 从当前安装提取 AST 界面文案（维护用）
    Extract {
        /// 输出 JSON 文件路径
        #[arg(short, long, value_name = "FILE")]
        out: PathBuf,
        /// 仅输出当前词库尚未覆盖的条目
        #[arg(long)]
        missing_only: bool,
    },
}

fn main() -> ExitCode {
    init_console();
    let cli = Cli::parse();
    let interactive = cli.command.is_none();

    let result = match &cli.command {
        None => run_interactive(&cli),
        Some(cmd) => run_subcommand(&cli, cmd),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("\n[错误] {err:#}");
            if interactive {
                pause_before_exit();
            }
            ExitCode::FAILURE
        }
    }
}

fn load_dict(path: Option<&Path>) -> Result<Dictionary> {
    match path {
        Some(p) => Dictionary::load_file(p),
        None => Dictionary::load_embedded(),
    }
}

fn run_subcommand(cli: &Cli, cmd: &Commands) -> Result<()> {
    let install = Installation::detect(cli.app_dir.as_deref())?;
    let data_dir = cli.data_dir.as_deref();

    match cmd {
        Commands::Status { json } => {
            let st = patcher::status(&install, data_dir)?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                let dict = load_dict(cli.dict.as_deref())?;
                print_status_card(&st, &dict);
            }
        }
        Commands::Apply {
            dry_run,
            yes,
            kill,
            force_exe_hash,
        } => {
            let dict = load_dict(cli.dict.as_deref())?;
            if !dry_run && !install.running_pids().is_empty() {
                if *kill {
                    println!("正在关闭运行中的 Antigravity 进程...");
                    stop_running_processes(&install)?;
                } else {
                    anyhow::bail!(
                        "检测到 Antigravity 正在运行，请先退出（含系统托盘），或追加 --kill 参数"
                    );
                }
            }
            if !dry_run && !yes {
                println!(
                    "即将汉化 Antigravity {} ({})",
                    install.version,
                    install.root.display()
                );
                if !prompt_yes_no("确认继续？[Y/n]: ", true)? {
                    println!("已取消。");
                    return Ok(());
                }
            }
            println!(
                "{} Antigravity {}...",
                if *dry_run { "正在演练" } else { "正在汉化" },
                install.version
            );
            let sum = patcher::apply(&install, &dict, data_dir, *dry_run, *force_exe_hash)?;
            print_apply_summary(&sum);
        }
        Commands::Restore { yes, kill } => {
            if !install.running_pids().is_empty() {
                if *kill {
                    println!("正在关闭运行中的 Antigravity 进程...");
                    stop_running_processes(&install)?;
                } else {
                    anyhow::bail!(
                        "检测到 Antigravity 正在运行，请先退出（含系统托盘），或追加 --kill 参数"
                    );
                }
            }
            if !yes {
                println!(
                    "即将恢复 Antigravity {} ({}) 为原版",
                    install.version,
                    install.root.display()
                );
                if !prompt_yes_no("确认恢复？[y/N]: ", false)? {
                    println!("已取消。");
                    return Ok(());
                }
            }
            let rec = patcher::restore(&install, data_dir)?;
            println!("[完成] 已恢复 Antigravity {} 原版文件。", rec.app_version);
        }
        Commands::Verify => {
            let dict = load_dict(cli.dict.as_deref())?;
            println!("正在解析并复验 Antigravity {}...", install.version);
            let rep = patcher::verify(&install, &dict, data_dir)?;
            println!("目标版本：{}（词库适配 {}，共 {} 条）", rep.app_version, rep.dict_version, rep.dict_entries);
            println!(
                "桌面壳  ：命中 {} / 保留 {} / 未译 {}（候选 {}）",
                rep.desktop_translated, rep.desktop_skipped, rep.desktop_untranslated, rep.desktop_candidates
            );
            println!(
                "前端 UI ：命中 {} / 保留 {} / 未译 {}（候选 {}）",
                rep.web_translated, rep.web_skipped, rep.web_untranslated, rep.web_candidates
            );
            println!(
                "未命中词条：exact {} 条，templates {} 条",
                rep.unused_exact, rep.unused_templates
            );
            println!("[通过] 词库占位符与回写 JS 语法校验全部通过。");
        }
        Commands::Extract { out, missing_only } => {
            let dict = if *missing_only {
                Some(load_dict(cli.dict.as_deref())?)
            } else {
                None
            };
            println!("正在提取 Antigravity {} 界面文案...", install.version);
            let rep = patcher::extract_strings(&install, data_dir, dict.as_ref(), *missing_only)?;
            if let Some(parent) = out.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            fs::write(out, serde_json::to_string_pretty(&rep)?)?;
            println!(
                "[完成] 已导出 {} 条去重文案（exact {}，templates {}）-> {}",
                rep.total_unique,
                rep.exact_count,
                rep.template_count,
                out.display()
            );
        }
    }
    Ok(())
}

fn run_interactive(cli: &Cli) -> Result<()> {
    println!("==========================================");
    println!("  Antigravity 简体中文静态汉化工具 v{}", env!("CARGO_PKG_VERSION"));
    println!("==========================================\n");

    let dict = load_dict(cli.dict.as_deref())?;
    let install = Installation::detect(cli.app_dir.as_deref())?;
    let data_dir = cli.data_dir.as_deref();

    loop {
        let st = patcher::status(&install, data_dir)?;
        print_status_card(&st, &dict);

        if !st.running_pids.is_empty() {
            println!(
                "\n[提示] 检测到 Antigravity 正在运行（{} 个进程）。",
                st.running_pids.len()
            );
        }

        println!();
        match st.state {
            InstallState::Patched => println!("  [1] 重新汉化 / 刷新译文（默认，直接回车）"),
            _ => println!("  [1] 开始汉化（默认，直接回车）"),
        }
        if st.can_restore {
            println!("  [2] 恢复原版");
        }
        println!("  [3] 校验词库覆盖率（不改文件）");
        println!("  [0] 退出\n");

        let choice = prompt_line("请选择操作 [1]: ")?;
        match choice.trim() {
            "" | "1" => {
                if !ensure_stopped_interactive(&install)? {
                    continue;
                }
                println!("\n正在解析并生成中文资源，请稍候...");
                match patcher::apply(&install, &dict, data_dir, false, false) {
                    Ok(sum) => {
                        println!();
                        print_apply_summary(&sum);
                        println!("\n现在可以重新打开 Antigravity App 了。");
                        pause_before_exit();
                        return Ok(());
                    }
                    Err(err) => {
                        eprintln!("\n[失败] {err:#}\n");
                    }
                }
            }
            "2" if st.can_restore => {
                if !ensure_stopped_interactive(&install)? {
                    continue;
                }
                if !prompt_yes_no("确认恢复为原版文件？[y/N]: ", false)? {
                    println!("已取消。\n");
                    continue;
                }
                match patcher::restore(&install, data_dir) {
                    Ok(rec) => {
                        println!("\n[完成] 已恢复 Antigravity {} 原版文件。", rec.app_version);
                        pause_before_exit();
                        return Ok(());
                    }
                    Err(err) => {
                        eprintln!("\n[失败] {err:#}\n");
                    }
                }
            }
            "3" => {
                println!("\n正在校验，请稍候...");
                match patcher::verify(&install, &dict, data_dir) {
                    Ok(rep) => {
                        println!(
                            "桌面壳：命中 {} / 未译 {} | 前端 UI：命中 {} / 未译 {}（语法校验通过）\n",
                            rep.desktop_translated,
                            rep.desktop_untranslated,
                            rep.web_translated,
                            rep.web_untranslated
                        );
                    }
                    Err(err) => eprintln!("\n[失败] {err:#}\n"),
                }
            }
            "0" | "q" | "Q" => return Ok(()),
            _ => println!("无效选项，请重新输入。\n"),
        }
    }
}

fn ensure_stopped_interactive(install: &Installation) -> Result<bool> {
    loop {
        let pids = install.running_pids();
        if pids.is_empty() {
            return Ok(true);
        }
        println!(
            "\nAntigravity 正在运行（{} 个进程），请先退出（含系统托盘）。",
            pids.len()
        );
        let ans = prompt_line("按回车重新检测，输入 K 自动关闭进程，输入 C 返回菜单: ")?;
        match ans.trim().to_ascii_lowercase().as_str() {
            "" => continue,
            "k" => {
                println!("正在关闭 Antigravity...");
                stop_running_processes(install)?;
                return Ok(true);
            }
            "c" => return Ok(false),
            _ => continue,
        }
    }
}

fn print_status_card(st: &patcher::StatusReport, dict: &Dictionary) {
    let state_label = match st.state {
        InstallState::Stock => "原版（未汉化）",
        InstallState::Patched => "已汉化",
        InstallState::UpdatedAfterPatch => "检测到官方更新（原版，可重新汉化）",
    };
    println!("安装目录：{}", st.root);
    println!("当前版本：{}", st.app_version);
    println!(
        "内置词库：适配 {}（{} 条：精确 {} / 模板 {}）",
        dict.target_version,
        dict.total_entries(),
        dict.exact.len(),
        dict.templates.len()
    );
    println!("当前状态：{state_label}");
    if let Some(ref rec) = st.active_receipt {
        println!(
            "上次应用：桌面 {} 处，前端 {} 处（词库 {}）",
            rec.desktop_translated, rec.web_translated, rec.dict_version
        );
    }
    println!(
        "签名保护：{}",
        if st.fuse_enforced {
            "ASAR 校验已启用（将同步更新 Antigravity.exe 哈希）"
        } else {
            "ASAR 校验未启用（保留 Antigravity.exe 原始数字签名）"
        }
    );
}

fn print_apply_summary(sum: &patcher::ApplySummary) {
    let prefix = if sum.dry_run { "[演练]" } else { "[完成]" };
    println!("{prefix} Antigravity {} 汉化处理完成：", sum.app_version);
    println!(
        "  桌面壳  ：修改 {} 个脚本，应用 {} 处译文（未译 {}）",
        sum.desktop_files_changed, sum.desktop_translated, sum.desktop_untranslated
    );
    println!(
        "  前端 UI ：应用 {} 处译文（未译 {}）",
        sum.web_translated, sum.web_untranslated
    );
    println!(
        "  主程序  ：{}",
        if sum.exe_patched {
            "已同步更新 ASAR 完整性哈希"
        } else {
            "未修改（保留原始数字签名）"
        }
    );
    if !sum.dry_run {
        println!("  备份目录：{}", sum.backup_dir.display());
    }
    for n in &sum.notices {
        println!("  [说明] {n}");
    }
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut buf = String::new();
    io::stdin().read_line(&mut buf)?;
    Ok(buf)
}

fn prompt_yes_no(prompt: &str, default: bool) -> Result<bool> {
    let raw = prompt_line(prompt)?;
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Ok(default);
    }
    Ok(matches!(s.as_str(), "y" | "yes" | "1"))
}

fn pause_before_exit() {
    let _ = prompt_line("\n按回车键退出...");
}
