mod config;
mod devices;
mod doctor;
mod init;
mod jobs;
mod live;
mod report;
mod review;
mod state;
mod terminal;
mod views;
mod worker;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use config::Config;
use jobs::{Mode, Task};
use std::{io::IsTerminal, path::PathBuf};

#[derive(Parser)]
#[command(version, about = "Verified Linux backups for removable disks")]
struct Cli {
    /// TOML path. Defaults to /etc/plugbak.toml, or ./plugbak.local.toml for init.
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Emit machine-readable output (except the interactive init wizard).
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// 交互创建备份配置，不挂盘、不登记、不启动任务。
    Init {
        /// 仅预览配置，不写入文件。
        #[arg(long)]
        dry_run: bool,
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
    if let Cmd::Init { dry_run } = command {
        anyhow::ensure!(
            !cli.json,
            "init 是交互向导，不支持 --json。预览请用 init --dry-run"
        );
        return init::run(
            cli.config.unwrap_or_else(|| "plugbak.local.toml".into()),
            dry_run,
        );
    }
    let config = cli.config.unwrap_or_else(|| "/etc/plugbak.toml".into());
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
    let cfg = Config::load(&config)?;
    let task = |name| Task::new(&cfg, name, now);
    let result = match command {
        Cmd::ArchiveWorker | Cmd::Init { .. } | Cmd::Analyze { .. } | Cmd::Doctor { .. } => {
            unreachable!()
        }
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
