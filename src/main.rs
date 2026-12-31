mod config;
mod devices;
mod doctor;
mod init;
mod jobs;
mod live;
mod report;
mod review;
mod service;
mod state;
mod terminal;
mod update;
mod views;
mod worker;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use config::Config;
use jobs::{Mode, Task};
use std::{io::IsTerminal, path::PathBuf};

const SYSTEM_CONFIG: &str = "/etc/plugbak.toml";
const SYSTEM_BIN: &str = "/usr/local/bin/plugbak";
const DRAFT: &str = "plugbak.local.toml";

#[derive(Parser)]
#[command(version, about = "Verified Linux backups for removable disks")]
struct Cli {
    /// 默认读取 /etc/plugbak.toml。init 默认写入 ./plugbak.local.toml。
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,
    /// 输出机器可读结果。init、install、update 和 uninstall 不支持此选项。
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// 交互创建备份配置，不挂盘、不登记、不启动任务。
    Init {
        /// 从主目录中推荐常用资料目录和保留方式。
        #[arg(long)]
        quick: bool,
        /// 仅预览配置，不写入文件。
        #[arg(long)]
        dry_run: bool,
    },
    /// 从当前程序安装系统副本和 systemd 模板。首次安装需 --config，不启用任务。
    Install,
    /// 查看 GitHub main 的提交，经确认后更新 Cargo 命令和已有的系统副本。
    Update(update::Options),
    /// 预览移除系统副本和模板。保留配置、凭据、索引和备份。
    Uninstall {
        /// 确认仅移除经过核对的系统组件。
        #[arg(long)]
        confirm: bool,
    },
    /// Read the last host-side observation, without opening a backup disk.
    Status { job: Option<String> },
    /// Observe active jobs. Press q or Ctrl+C to leave without stopping them.
    Watch {
        job: Option<String>,
        /// Print a single observation (also the default for JSON and non-interactive output).
        #[arg(long)]
        once: bool,
    },
    /// List last indexed restore points, without mounting a target.
    History { job: Option<String> },
    /// Diagnose recorded failures, freshness and scheduling without opening backup disks.
    Doctor { job: Option<String> },
    /// Inspect retention interactively on an already accessible target. Never deletes.
    Review { job: String },
    /// Inspect a local directory's filesystem or an already accessible backup target.
    Analyze {
        #[arg(required_unless_present = "filesystem", conflicts_with = "filesystem")]
        job: Option<String>,
        #[arg(long, value_name = "DIRECTORY")]
        filesystem: Option<PathBuf>,
        /// Include logical sizes and top-level directory names from archive manifests.
        #[arg(long, requires = "job")]
        by_directory: bool,
    },
    /// Validate the TOML and all task references without touching any disk target.
    CheckConfig,
    /// Register a connected target, without replacing conflicting markers.
    Enroll { target: String },
    /// Back up now, or reconcile a previous interrupted attempt.
    Run { job: String },
    /// Scheduler entry point: daily backup, monthly drill and Btrfs scrub.
    Tick { job: String },
    /// Check the last backup and actually restore a sample.
    Verify { job: String },
    /// Copy a file out of a restore point without replacing an existing file.
    Restore {
        job: String,
        id: String,
        relative: PathBuf,
        output: PathBuf,
    },
    /// Preview retention; only a matching --confirm token permits execution.
    Clean {
        job: String,
        #[arg(long)]
        confirm: Option<String>,
    },
    #[command(hide = true)]
    ArchiveWorker,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let brief = cli.command.is_none();
    let command = cli.command.unwrap_or(Cmd::Status { job: None });
    if matches!(command, Cmd::ArchiveWorker) {
        return worker::child();
    }
    if let Cmd::Init { dry_run, quick } = command {
        ensure!(
            !cli.json,
            "init 是交互向导，不支持 --json。预览请用 init --dry-run"
        );
        return init::run(cli.config.unwrap_or_else(|| DRAFT.into()), dry_run, quick);
    }
    if matches!(command, Cmd::Install) {
        ensure!(!cli.json, "install 不支持 --json");
        return service::install(cli.config.as_deref());
    }
    if let Cmd::Update(options) = command {
        ensure!(
            !cli.json && cli.config.is_none(),
            "update 不接受 --config 或 --json；只查看远端提交请用 update --check"
        );
        return update::run(options);
    }
    if let Cmd::Uninstall { confirm } = command {
        ensure!(
            !cli.json && cli.config.is_none(),
            "uninstall 只管理本机系统组件，不接受 --config 或 --json"
        );
        return service::uninstall(confirm);
    }
    let default_config = cli.config.is_none();
    let config = cli.config.unwrap_or_else(|| SYSTEM_CONFIG.into());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock before epoch")?
        .as_secs();
    if let Cmd::Analyze {
        job,
        filesystem,
        by_directory,
    } = command
    {
        return report::show(
            &config,
            job.as_deref(),
            filesystem.as_deref(),
            by_directory,
            cli.json,
            now,
        );
    }
    if let Cmd::Doctor { job } = command {
        if !doctor::run(&config, job.as_deref(), now, cli.json)? {
            std::process::exit(1);
        }
        return Ok(());
    }
    let _lease = match command {
        Cmd::Enroll { .. }
        | Cmd::Run { .. }
        | Cmd::Tick { .. }
        | Cmd::Verify { .. }
        | Cmd::Restore { .. }
        | Cmd::Clean { .. } => service::job_lease()?,
        _ => None,
    };
    let cfg = match Config::load(&config) {
        // A typo, invalid TOML, unreadable file or dangling link is not a first run.
        Err(e)
            if brief
                && default_config
                && e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                && config
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            ensure!(
                !cli.json && terminal::interactive() && !rustix::process::geteuid().is_root(),
                "未找到 {SYSTEM_CONFIG}。以普通用户运行 plugbak init --quick，或用 plugbak --config 文件路径 查看已有任务。"
            );
            return init::welcome(now);
        }
        result => result?,
    };
    let task = |name| Task::new(&cfg, name, now);
    let result = match command {
        Cmd::ArchiveWorker
        | Cmd::Init { .. }
        | Cmd::Analyze { .. }
        | Cmd::Doctor { .. }
        | Cmd::Install
        | Cmd::Update(_)
        | Cmd::Uninstall { .. } => unreachable!(),
        Cmd::Status { job } => views::query(&cfg, job.as_deref(), now)?,
        Cmd::Watch { job, once } => return views::watch(&cfg, job.as_deref(), once, cli.json),
        Cmd::History { job } => return views::history(&cfg, job.as_deref(), now, cli.json),
        Cmd::Review { job } => {
            if !cli.json && std::io::stderr().is_terminal() {
                eprintln!("正在核对来源与归档，仅读取，不会清理…");
            }
            let plan = task(&job)?.review()?;
            return review::run(&job, plan, cli.json);
        }
        Cmd::CheckConfig => serde_json::json!({"targets":cfg.targets.len(),"jobs":cfg.jobs.len()}),
        Cmd::Enroll { target } => jobs::enroll(&cfg, &target, now)?,
        Cmd::Tick { job } => task(&job)?.execute(Mode::Tick)?,
        Cmd::Run { job } => task(&job)?.execute(Mode::Run)?,
        Cmd::Verify { job } => task(&job)?.execute(Mode::Verify)?,
        Cmd::Restore {
            job,
            id,
            relative,
            output,
        } => task(&job)?.restore(&id, &relative, &output)?,
        Cmd::Clean { job, confirm } => task(&job)?.clean(confirm)?,
    };
    if cli.json {
        println!("{result}");
    } else if result.get("attempt").is_some()
        || (result.is_array() && result[0].get("attempt").is_some())
    {
        views::status(&result, brief, live::now());
    } else {
        println!("{}", serde_json::to_string_pretty(&result)?);
    }
    Ok(())
}
