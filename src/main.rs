use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};

use yexi_antigravity_toolbox::dict::Dictionary;
use yexi_antigravity_toolbox::locate::{Installation, init_console, stop_running_processes};
use yexi_antigravity_toolbox::lossless::{
    CompressConfig, DEFAULT_JPEG_QUALITY, DEFAULT_MAX_BYTES_MB, DEFAULT_MAX_SIDE,
    DEFAULT_TRANSCODE_MIN_BYTES, PROBE_MAX_BYTES_MB,
};
use yexi_antigravity_toolbox::patcher::{self, ApplyOptions, InstallState};
use yexi_antigravity_toolbox::prompt_rules::RuleState;

#[derive(Parser)]
#[command(
    name = "YexiAntigravityToolbox",
    version,
    about = "yexi 个人反重力工具箱 — Antigravity App 离线静态汉化、无损粘贴与验证码规则放开工具"
)]
struct Cli {
    /// 手动指定 Antigravity 安装目录
    #[arg(long, global = true, value_name = "DIR")]
    app_dir: Option<PathBuf>,

    /// 自定义备份数据目录（默认 %LOCALAPPDATA%\\YexiAntigravityToolbox）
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
    /// 应用或刷新静态补丁（默认同时启用简体中文汉化 + 无损粘贴 + 验证码规则放开）
    Apply {
        /// 关闭简体中文汉化（仅应用其他已启用功能）
        #[arg(long)]
        no_zh: bool,
        /// 关闭图片无损粘贴（若之前已改写后端 32 字节则自动还原）
        #[arg(long)]
        no_lossless: bool,
        /// 关闭验证码/反机器人规则放开（若之前已改写则自动恢复官方原文）
        #[arg(long)]
        no_prompt_rules: bool,
        /// 探测预设：将无损粘贴 Base64 体积上限设为 50 MiB
        #[arg(long)]
        probe: bool,
        /// 无损粘贴 Base64 体积上限（MiB，1~512，默认 20）
        #[arg(long, default_value_t = DEFAULT_MAX_BYTES_MB)]
        max_bytes_mb: u64,
        /// 无损粘贴最大边长上限（px，>=1024，默认 100000 等价禁用缩放）
        #[arg(long, default_value_t = DEFAULT_MAX_SIDE)]
        max_side: i64,
        /// 超体积兜底 JPEG 质量（1~100，默认 100）
        #[arg(long, default_value_t = DEFAULT_JPEG_QUALITY)]
        jpeg_quality: i64,
        /// PNG 强转 JPEG 阈值字节数（默认 0 彻底禁用转码）
        #[arg(long, default_value_t = DEFAULT_TRANSCODE_MIN_BYTES)]
        transcode_min_bytes: i64,
        /// 仅演练解析与匹配，不修改任何文件
        #[arg(long)]
        dry_run: bool,
        /// 跳过交互确认
        #[arg(short, long)]
        yes: bool,
        /// 自动结束正在运行的 Antigravity 进程
        #[arg(long)]
        kill: bool,
        /// 完成后自动重启 Antigravity App
        #[arg(long)]
        relaunch: bool,
        /// 即使 Electron ASAR 校验 fuse 未开启也强制同步更新 Antigravity.exe 中的哈希
        #[arg(long)]
        force_exe_hash: bool,
    },
    /// 从原版备份逐字节恢复（app.asar + language_server.exe + Antigravity.exe）
    Restore {
        /// 跳过交互确认
        #[arg(short, long)]
        yes: bool,
        /// 自动结束正在运行的 Antigravity 进程
        #[arg(long)]
        kill: bool,
        /// 恢复完成后自动重启 Antigravity App
        #[arg(long)]
        relaunch: bool,
    },
    /// 查看当前安装、汉化、无损粘贴与验证码规则状态
    Status {
        /// 以 JSON 格式输出
        #[arg(long)]
        json: bool,
    },
    /// 校验词库覆盖率、无损粘贴位点、规则副本与叠加回写 JS 语法（不改文件）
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
            no_zh,
            no_lossless,
            no_prompt_rules,
            probe,
            max_bytes_mb,
            max_side,
            jpeg_quality,
            transcode_min_bytes,
            dry_run,
            yes,
            kill,
            relaunch,
            force_exe_hash,
        } => {
            let enable_zh = !*no_zh;
            let enable_lossless = !*no_lossless;
            let enable_prompt_rules = !*no_prompt_rules;
            let effective_mb = if *probe { PROBE_MAX_BYTES_MB } else { *max_bytes_mb };
            let lossless_config =
                CompressConfig::from_mb(effective_mb, *max_side, *jpeg_quality, *transcode_min_bytes)?;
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
                    "即将处理 Antigravity {} ({})",
                    install.version,
                    install.root.display()
                );
                println!("  简体中文汉化：{}", if enable_zh { "启用" } else { "关闭" });
                println!(
                    "  图片无损粘贴：{}",
                    if enable_lossless {
                        format!("启用（{}）", lossless_config.format_summary())
                    } else {
                        "关闭".into()
                    }
                );
                println!(
                    "  验证码规则放开：{}",
                    if enable_prompt_rules {
                        "启用（等长改写内置规则副本）"
                    } else {
                        "关闭"
                    }
                );
                if !prompt_yes_no("确认继续？[Y/n]: ", true)? {
                    println!("已取消。");
                    return Ok(());
                }
            }
            println!(
                "{} Antigravity {}...",
                if *dry_run { "正在演练" } else { "正在应用补丁" },
                install.version
            );
            let opts = ApplyOptions {
                enable_zh,
                enable_lossless,
                lossless_config,
                enable_prompt_rules,
                dry_run: *dry_run,
                force_exe_hash: *force_exe_hash,
            };
            let sum = patcher::apply(&install, &dict, data_dir, opts)?;
            print_apply_summary(&sum);
            if *relaunch && !dry_run {
                let args = install.launch_detached()?;
                print_launched_notice(args.as_deref());
            }
        }
        Commands::Restore {
            yes,
            kill,
            relaunch,
        } => {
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
                    "即将恢复 Antigravity {} ({}) 为官方原版",
                    install.version,
                    install.root.display()
                );
                if !prompt_yes_no("确认恢复？[y/N]: ", false)? {
                    println!("已取消。");
                    return Ok(());
                }
            }
            let sum = patcher::restore(&install, data_dir)?;
            print_restore_summary(&sum);
            if *relaunch {
                let args = install.launch_detached()?;
                print_launched_notice(args.as_deref());
            }
        }
        Commands::Verify => {
            let dict = load_dict(cli.dict.as_deref())?;
            println!("正在解析并复验 Antigravity {}...", install.version);
            let rep = patcher::verify(&install, &dict, data_dir)?;
            println!(
                "目标版本：{}（词库适配 {}，共 {} 条）",
                rep.app_version, rep.dict_version, rep.dict_entries
            );
            println!(
                "桌面壳  ：命中 {} / 保留 {} / 未译 {}（候选 {}）",
                rep.desktop_translated,
                rep.desktop_skipped,
                rep.desktop_untranslated,
                rep.desktop_candidates
            );
            println!(
                "前端 UI ：命中 {} / 保留 {} / 未译 {}（候选 {}）",
                rep.web_translated, rep.web_skipped, rep.web_untranslated, rep.web_candidates
            );
            if rep.i18n_catalog.present {
                let ic = rep.i18n_catalog;
                println!(
                    "官方 i18n：总计 {} / 官方已译 {} / 补齐漏译 {} / 保留 {} / 未译 {}（激活位点 {} 处）",
                    ic.total_keys,
                    ic.official_translated,
                    ic.patched_gaps,
                    ic.skipped_known,
                    ic.untranslated,
                    ic.locale_hook_sites
                );
            }
            println!(
                "未命中词条：exact {} 条，templates {} 条",
                rep.unused_exact, rep.unused_templates
            );
            println!(
                "动态 RPC：RPC 包装 {} 处，远端配置 {} 处（动态词条 {} 条）",
                rep.dynamic_zh.rpc_sites, rep.dynamic_zh.p4k_sites, rep.dynamic_zh.entries
            );
            println!(
                "无损前端：fileSites={}，dataUrlSites={}{}",
                rep.lossless_ui.file_sites,
                rep.lossless_ui.data_url_sites,
                if rep.lossless_ui.already_patched {
                    "（已打标记）"
                } else {
                    ""
                }
            );
            println!("无损后端：{}", rep.backend_state);
            let prs = rep.prompt_rule_stats;
            println!(
                "规则副本：原文 {} / 已放开 {} / 未找到 {} / 多处命中 {}（共 {} 处）",
                prs.stock,
                prs.allowed,
                prs.missing,
                prs.ambiguous,
                prs.total()
            );
            if prs.missing > 0 || prs.ambiguous > 0 {
                let details: Vec<String> = rep
                    .prompt_rules
                    .iter()
                    .filter(|r| !matches!(r.state, RuleState::Stock | RuleState::Allowed))
                    .map(|r| match r.state {
                        RuleState::Missing => format!("{}（未找到）", r.label),
                        RuleState::Ambiguous(n) => format!("{}（命中 {} 处）", r.label, n),
                        _ => String::new(),
                    })
                    .collect();
                println!("  [注意] 异常规则副本：{}", details.join("、"));
            }
            if rep.combined_syntax_ok {
                if prs.ambiguous > 0 {
                    println!(
                        "[警告] 词库与无损叠加校验通过，但存在 {} 处多处命中的规则副本，启用规则放开时将中止以避免误改。",
                        prs.ambiguous
                    );
                } else if prs.missing > 0 {
                    println!(
                        "[通过] 词库占位符、无损位点与叠加回写 JS 语法校验通过（有 {} 处规则副本未找到，应用时将跳过）。",
                        prs.missing
                    );
                } else {
                    println!("[通过] 词库占位符、无损位点、规则副本与叠加回写 JS 语法校验全部通过。");
                }
            }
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
    println!("================================================");
    println!(
        "  yexi 个人反重力工具箱 v{}",
        env!("CARGO_PKG_VERSION")
    );
    println!("  YexiAntigravityToolbox (离线静态 · 零常驻)");
    println!("================================================\n");

    let dict = load_dict(cli.dict.as_deref())?;
    let install = Installation::detect(cli.app_dir.as_deref())?;
    let data_dir = cli.data_dir.as_deref();

    loop {
        let st = patcher::status(&install, data_dir)?;
        print_status_card(&st, &dict);

        if st.server_hash_mismatch {
            println!("\n[提醒] 检测到 language_server.exe 哈希与前端覆写记录不一致，直接选 [1] 即可统一刷新。");
        }
        if !st.running_pids.is_empty() {
            println!(
                "\n[提示] 检测到 Antigravity 正在运行（{} 个进程）。",
                st.running_pids.len()
            );
        }

        let rs = st.prompt_rule_stats;
        let prompt_rules_on = rs.any_allowed();
        let prompt_rule_badge = if rs.fully_allowed() {
            "已放开".to_string()
        } else if rs.any_allowed() {
            format!("部分已放开 {}/{}", rs.allowed, rs.total())
        } else {
            "未放开".to_string()
        };

        println!();
        println!("  [1] 一键全开：简体中文汉化 + 无损粘贴（20 MiB）+ 验证码规则放开（默认直接回车）");
        println!("  [2] 仅简体中文汉化（关闭/还原无损粘贴，保持当前规则放开状态）");
        println!("  [3] 仅无损粘贴（20 MiB，保持英文界面与当前规则放开状态）");
        println!("  [4] 自定义无损粘贴参数 / 50 MiB 探测模式（可选汉化，保持当前规则放开状态）");
        if st.can_restore {
            println!("  [5] 恢复官方原版（逐字节还原全部修改）");
        }
        println!("  [6] 校验词库覆盖率、无损位点与规则副本（不改文件）");
        println!("  [7] 单独切换验证码规则放开（当前：{prompt_rule_badge}）");
        println!("  [0] 退出\n");

        let choice = prompt_line("请选择操作 [1]: ")?;
        match choice.trim() {
            "" | "1" => {
                if execute_interactive_apply(&install, &dict, data_dir, ApplyOptions::default())? {
                    return Ok(());
                }
            }
            "2" => {
                let opts = ApplyOptions {
                    enable_zh: true,
                    enable_lossless: false,
                    enable_prompt_rules: prompt_rules_on,
                    ..Default::default()
                };
                if execute_interactive_apply(&install, &dict, data_dir, opts)? {
                    return Ok(());
                }
            }
            "3" => {
                let opts = ApplyOptions {
                    enable_zh: false,
                    enable_lossless: true,
                    enable_prompt_rules: prompt_rules_on,
                    ..Default::default()
                };
                if execute_interactive_apply(&install, &dict, data_dir, opts)? {
                    return Ok(());
                }
            }
            "7" => {
                let rec = st.active_receipt.as_ref();
                let enable_zh = rec.is_some_and(|r| r.zh_enabled);
                let enable_lossless = rec.is_some_and(|r| r.lossless_enabled);
                let target_prompt_rules = !prompt_rules_on;
                if !enable_zh && !enable_lossless && !target_prompt_rules {
                    if !st.can_restore {
                        eprintln!("\n[提示] 当前未检测到其他已启用项且无匹配备份，请使用 restore 或重新应用。\n");
                        continue;
                    }
                    if !ensure_stopped_interactive(&install)? {
                        continue;
                    }
                    match patcher::restore(&install, data_dir) {
                        Ok(sum) => {
                            println!();
                            print_restore_summary(&sum);
                            offer_relaunch(&install);
                            pause_before_exit();
                            return Ok(());
                        }
                        Err(err) => eprintln!("\n[失败] {err:#}\n"),
                    }
                    continue;
                }
                let opts = ApplyOptions {
                    enable_zh,
                    enable_lossless,
                    lossless_config: rec
                        .and_then(|r| r.lossless_config)
                        .unwrap_or(CompressConfig::DEFAULT_LOSSLESS),
                    enable_prompt_rules: target_prompt_rules,
                    ..Default::default()
                };
                if execute_interactive_apply(&install, &dict, data_dir, opts)? {
                    return Ok(());
                }
            }
            "4" => {
                let cfg = match prompt_custom_lossless_config() {
                    Ok(c) => c,
                    Err(err) => {
                        eprintln!("\n[输入无效] {err:#}\n");
                        continue;
                    }
                };
                let enable_zh = prompt_yes_no("同时启用简体中文汉化？[Y/n]: ", true)?;
                let opts = ApplyOptions {
                    enable_zh,
                    enable_lossless: true,
                    lossless_config: cfg,
                    enable_prompt_rules: prompt_rules_on,
                    ..Default::default()
                };
                if execute_interactive_apply(&install, &dict, data_dir, opts)? {
                    return Ok(());
                }
            }
            "5" if st.can_restore => {
                if !ensure_stopped_interactive(&install)? {
                    continue;
                }
                if !prompt_yes_no("确认恢复为官方原版文件？[y/N]: ", false)? {
                    println!("已取消。\n");
                    continue;
                }
                match patcher::restore(&install, data_dir) {
                    Ok(sum) => {
                        println!();
                        print_restore_summary(&sum);
                        offer_relaunch(&install);
                        pause_before_exit();
                        return Ok(());
                    }
                    Err(err) => eprintln!("\n[失败] {err:#}\n"),
                }
            }
            "6" => {
                println!("\n正在校验，请稍候...");
                match patcher::verify(&install, &dict, data_dir) {
                    Ok(rep) => {
                        let prs = rep.prompt_rule_stats;
                        println!(
                            "桌面壳：命中 {} / 未译 {} | 前端 UI：命中 {} / 未译 {}",
                            rep.desktop_translated,
                            rep.desktop_untranslated,
                            rep.web_translated,
                            rep.web_untranslated
                        );
                        if rep.i18n_catalog.present {
                            let ic = rep.i18n_catalog;
                            println!(
                                "官方 i18n：官方已译 {} + 补齐 {} / 保留 {} / 未译 {}（激活 {} 处）",
                                ic.official_translated,
                                ic.patched_gaps,
                                ic.skipped_known,
                                ic.untranslated,
                                ic.locale_hook_sites
                            );
                        }
                        println!(
                            "无损前端：fileSites={}，dataUrlSites={} | 后端：{}",
                            rep.lossless_ui.file_sites,
                            rep.lossless_ui.data_url_sites,
                            rep.backend_state
                        );
                        println!(
                            "规则副本：原文 {} / 已放开 {} / 未找到 {} / 多处命中 {}（共 {} 处）",
                            prs.stock,
                            prs.allowed,
                            prs.missing,
                            prs.ambiguous,
                            prs.total()
                        );
                        if prs.ambiguous > 0 {
                            println!(
                                "[警告] 叠加语法校验通过，但有 {} 处规则副本命中多处，启用规则放开时将被中止。\n",
                                prs.ambiguous
                            );
                        } else if prs.missing > 0 {
                            println!(
                                "[通过] 叠加语法校验通过（有 {} 处规则副本未找到，应用时将跳过）。\n",
                                prs.missing
                            );
                        } else {
                            println!("[通过] 词库、无损位点、规则副本与叠加语法校验全部通过。\n");
                        }
                    }
                    Err(err) => eprintln!("\n[失败] {err:#}\n"),
                }
            }
            "0" | "q" | "Q" => return Ok(()),
            _ => println!("无效选项，请重新输入。\n"),
        }
    }
}

fn execute_interactive_apply(
    install: &Installation,
    dict: &Dictionary,
    data_dir: Option<&Path>,
    opts: ApplyOptions,
) -> Result<bool> {
    if !ensure_stopped_interactive(install)? {
        return Ok(false);
    }
    println!("\n正在解析并应用静态补丁，请稍候...");
    match patcher::apply(install, dict, data_dir, opts) {
        Ok(sum) => {
            println!();
            print_apply_summary(&sum);
            offer_relaunch(install);
            pause_before_exit();
            Ok(true)
        }
        Err(err) => {
            eprintln!("\n[失败] {err:#}\n");
            Ok(false)
        }
    }
}

fn prompt_custom_lossless_config() -> Result<CompressConfig> {
    println!("\n无损粘贴参数设置（直接回车使用默认值，输入 P 使用 50 MiB 探测预设）：");
    let mb_raw = prompt_line("  Base64 体积上限 MiB [20 / P=50]: ")?;
    let mb_trimmed = mb_raw.trim();
    if mb_trimmed.eq_ignore_ascii_case("p") {
        return CompressConfig::from_mb(
            PROBE_MAX_BYTES_MB,
            DEFAULT_MAX_SIDE,
            DEFAULT_JPEG_QUALITY,
            DEFAULT_TRANSCODE_MIN_BYTES,
        );
    }
    let max_mb: u64 = if mb_trimmed.is_empty() {
        DEFAULT_MAX_BYTES_MB
    } else {
        mb_trimmed.parse()?
    };
    let side_raw = prompt_line("  最大边长上限 px [100000]: ")?;
    let max_side: i64 = if side_raw.trim().is_empty() {
        DEFAULT_MAX_SIDE
    } else {
        side_raw.trim().parse()?
    };
    let q_raw = prompt_line("  超体积兜底 JPEG 质量 (1~100) [100]: ")?;
    let jpeg_q: i64 = if q_raw.trim().is_empty() {
        DEFAULT_JPEG_QUALITY
    } else {
        q_raw.trim().parse()?
    };
    let tc_raw = prompt_line("  PNG 转 JPEG 阈值字节 (0=禁用) [0]: ")?;
    let tc_min: i64 = if tc_raw.trim().is_empty() {
        DEFAULT_TRANSCODE_MIN_BYTES
    } else {
        tc_raw.trim().parse()?
    };
    CompressConfig::from_mb(max_mb, max_side, jpeg_q, tc_min)
}

fn print_launched_notice(inherited_args: Option<&str>) {
    match inherited_args {
        Some(args) => println!("[提示] 已启动 Antigravity App（沿用快捷方式参数：{args}）。"),
        None => println!("[提示] 已启动 Antigravity App。"),
    }
}

fn offer_relaunch(install: &Installation) {
    if let Ok(true) = prompt_yes_no("\n是否立即启动 Antigravity App？[Y/n]: ", true) {
        match install.launch_detached() {
            Ok(args) => print_launched_notice(args.as_deref()),
            Err(err) => eprintln!("[警告] 自动启动失败：{err:#}，请手动打开。"),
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
        InstallState::Stock => "官方原版（未应用补丁）",
        InstallState::Patched => "已应用静态补丁",
        InstallState::UpdatedAfterPatch => "检测到官方更新（原版，可重新应用）",
    };
    println!("安装目录：{}", st.root);
    println!("当前版本：{}", st.app_version);
    println!(
        "内置词库：适配 {}（{} 条：精确 {} / 模板 {} / 动态 {}）",
        dict.target_version,
        dict.total_entries(),
        dict.exact.len(),
        dict.templates.len(),
        dict.dynamic.len()
    );
    println!("当前状态：{state_label}");
    if let Some(ref rec) = st.active_receipt {
        let mut feats = Vec::new();
        if rec.zh_enabled {
            if rec.i18n_patched > 0 {
                feats.push(format!(
                    "汉化（桌面 {} / 前端 {} / i18n 补齐 {}）",
                    rec.desktop_translated, rec.web_translated, rec.i18n_patched
                ));
            } else {
                feats.push(format!(
                    "汉化（桌面 {} / 前端 {}）",
                    rec.desktop_translated, rec.web_translated
                ));
            }
        }
        if rec.lossless_enabled {
            feats.push(format!(
                "无损粘贴（file={}, dataUrl={}）",
                rec.lossless_file_sites, rec.lossless_data_url_sites
            ));
        }
        if rec.prompt_rules_enabled {
            feats.push(format!("验证码规则放开（{} 处）", rec.prompt_rules_applied.len()));
        }
        println!("已启用项：{}", feats.join(" + "));
    }
    println!("后端配置：{}", st.backend_state);
    let rs = st.prompt_rule_stats;
    println!(
        "验证码规则：{}",
        if rs.fully_allowed() {
            format!("已放开（{}/{} 处）", rs.allowed, rs.total())
        } else if rs.any_allowed() {
            format!(
                "部分已放开（已放开 {}/{} / 原文 {} / 未找到 {} / 多处命中 {}）",
                rs.allowed,
                rs.total(),
                rs.stock,
                rs.missing,
                rs.ambiguous
            )
        } else if rs.missing > 0 || rs.ambiguous > 0 {
            format!(
                "未放开（原文 {} / 已放开 {} / 未找到 {} / 多处命中 {}）",
                rs.stock, rs.allowed, rs.missing, rs.ambiguous
            )
        } else {
            format!("未放开（原文 {} / 已放开 {}）", rs.stock, rs.allowed)
        }
    );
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
    println!("{prefix} Antigravity {} 补丁处理完成：", sum.app_version);
    if sum.zh_enabled {
        println!(
            "  中文汉化：桌面 {} 个脚本（{} 处），前端 {} 处（未译 {}），动态 RPC {} 处",
            sum.desktop_files_changed,
            sum.desktop_translated,
            sum.web_translated,
            sum.web_untranslated,
            sum.dynamic_zh.total_sites()
        );
        if sum.i18n_catalog.present {
            let ic = sum.i18n_catalog;
            println!(
                "  官方 i18n：激活 zh-CN（{} 处）+ 补齐漏译 {} 条（总计已译 {}/{}，未译 {}）",
                ic.locale_hook_sites,
                ic.patched_gaps,
                ic.total_translated(),
                ic.total_keys,
                ic.untranslated
            );
        }
    } else {
        println!("  中文汉化：未启用（保持英文界面）");
    }
    if sum.lossless_enabled {
        println!(
            "  无损前端：fileSites={}，dataUrlSites={}（原字节直通，SVG 与 320px 缩略图保留）",
            sum.lossless_ui.file_sites, sum.lossless_ui.data_url_sites
        );
        if let (Some(off), Some(cfg)) = (sum.lossless_backend_offset, sum.lossless_config) {
            println!("  无损后端：@ 0x{off:x} -> {}", cfg.format_summary());
        }
    } else {
        println!("  无损粘贴：未启用（官方默认压缩）");
    }
    let rs = sum.prompt_rule_stats;
    if sum.prompt_rules_enabled {
        if rs.allowed > 0 {
            let verb = if sum.dry_run { "计划放开" } else { "已放开" };
            let labels = sum.prompt_rule_labels.join(" / ");
            let skipped_tail = if rs.missing > 0 {
                format!("；另有 {} 处未找到已跳过", rs.missing)
            } else {
                String::new()
            };
            println!(
                "  验证码规则：{verb}（{}/{} 处等长改写：{labels}{skipped_tail}）",
                rs.allowed,
                rs.total()
            );
        } else {
            println!(
                "  验证码规则：未命中（0/{} 处，当前版本原文可能已变化，已跳过）",
                rs.total()
            );
        }
    } else if rs.allowed > 0 {
        println!("  验证码规则：仍有 {} 处为放开状态", rs.allowed);
    } else {
        println!("  验证码规则：未启用（保留官方原文）");
    }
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

fn print_restore_summary(sum: &patcher::RestoreSummary) {
    let mut parts: Vec<String> = Vec::new();
    if sum.asar_restored {
        parts.push("app.asar".into());
    }
    if sum.server_restored {
        if sum.legacy_server_restored {
            parts.push("language_server.exe（含旧版内嵌 ZIP）".into());
        } else {
            let mut srv_parts = Vec::new();
            if sum.server_cfg_restored {
                srv_parts.push("32B 配置".to_string());
            }
            if sum.server_rules_restored > 0 {
                srv_parts.push(format!("{} 处规则原文", sum.server_rules_restored));
            }
            if srv_parts.is_empty() {
                parts.push("language_server.exe".into());
            } else {
                parts.push(format!("language_server.exe（{}）", srv_parts.join(" + ")));
            }
        }
    }
    if sum.exe_restored {
        parts.push("Antigravity.exe".into());
    }
    println!(
        "[完成] 已逐字节恢复 Antigravity {} 官方原版（{}）。",
        sum.app_version,
        parts.join(" / ")
    );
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
