mod config;
mod jobs;
mod report;
mod state;
mod worker;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use config::Config;
use jobs::{Mode, Task};
use serde_json::Value;
use std::{
    io::{self, IsTerminal},
    path::PathBuf,
};

#[derive(Parser)]
#[command(version, about = "Verified Linux backups for removable disks")]
struct Cli {
    /// TOML with targets and jobs. No repository credentials belong here.
    #[arg(long, global = true, default_value = "/etc/plugbak.toml")]
    config: PathBuf,
    /// Emit machine-readable output with no terminal escape sequences.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Read the last host-side observation, without opening a backup disk.
    Status { job: Option<String> },
    /// List last indexed restore points, without mounting a target.
    History { job: String },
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

fn show_status(value: &Value) {
    let color = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let attempt = value["attempt"].as_str().unwrap_or("unknown");
    let style = match attempt {
        "complete" => "32",
        "failed" => "31",
        "running" => "36",
        "waiting" => "33",
        _ => "90",
    };
    let label = if color {
        format!("\x1b[{style}m{attempt}\x1b[0m")
    } else {
        attempt.into()
    };
    let date = |stamp: &Value| {
        stamp
            .as_i64()
            .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
            .map(|dt| dt.with_timezone(&chrono::Local).format("%F %R").to_string())
            .unwrap_or_else(|| "—".into())
    };
    println!(
        "{} / {}    {label}    {}",
        value["job"].as_str().unwrap_or_default(),
        value["target"].as_str().unwrap_or_default(),
        date(&value["attempted_at"])
    );
    println!(
        "  Last backup   {}  {}",
        date(&value["last_success"]["created"]),
        value["last_success"]["id"].as_str().unwrap_or("")
    );
    println!(
        "  Restore drill {}    Scrub  {}",
        date(&value["last_drill"]),
        date(&value["last_scrub"])
    );
    if let (Some(free), Some(total)) = (value["space_free"].as_u64(), value["space_total"].as_u64())
    {
        println!(
            "  Last observed {:.1} / {:.1} GiB free",
            free as f64 / 1073741824.,
            total as f64 / 1073741824.
        );
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Cmd::Status { job: None });
    if matches!(command, Cmd::ArchiveWorker) {
        return worker::child();
    }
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
            &cli.config,
            job.as_deref(),
            filesystem.as_deref(),
            by_directory,
            cli.json,
            now,
        );
    }
    let cfg = Config::load(&cli.config)?;
    let task = |name| Task::new(&cfg, name, now);
    let result = match command {
        Cmd::ArchiveWorker | Cmd::Analyze { .. } => unreachable!(),
        Cmd::Status { job: Some(job) } => task(&job)?.query()?,
        Cmd::Status { job: None } => Value::Array(
            cfg.jobs
                .keys()
                .map(|name| task(name)?.query())
                .collect::<Result<_>>()?,
        ),
        Cmd::History { job } => task(&job)?.query()?["history"].take(),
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
    } else if result.get("attempt").is_some() {
        show_status(&result);
    } else if result.is_array() && result[0].get("attempt").is_some() {
        for item in result.as_array().unwrap() {
            show_status(item);
        }
    } else {
        println!("{}", serde_json::to_string_pretty(&result)?);
    }
    Ok(())
}
