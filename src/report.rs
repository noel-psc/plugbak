use crate::{
    config::{Config, Job},
    worker::{self, Action},
};
use anyhow::{Context, Result, ensure};
use plugbak::analysis::{self, ArchiveSummary, Filesystem};
use serde::Serialize;
use std::{
    io::{self, IsTerminal},
    path::Path,
};

#[derive(Serialize)]
struct Report {
    schema: u8,
    observed_at: u64,
    filesystem: Filesystem,
    archive: Option<ArchiveSummary>,
}

pub fn show(
    config: &Path,
    job: Option<&str>,
    path: Option<&Path>,
    by_directory: bool,
    json: bool,
    now: u64,
) -> Result<()> {
    let report = if let Some(path) = path {
        Report {
            schema: 1,
            observed_at: now,
            filesystem: analysis::filesystem(path)?,
            archive: None,
        }
    } else {
        let name = job.context("specify a job or --filesystem DIRECTORY")?;
        let cfg = Config::load(config)?;
        let (job, target) = cfg.job(name)?;
        target.inspect(|vol| {
            let archive = if matches!(job, Job::Archive { .. }) {
                let result =
                    worker::perform(&cfg, vol, name, now, Action::Analyze { by_directory })?;
                Some(result.analysis.context("missing archive analysis")?)
            } else {
                ensure!(
                    !by_directory,
                    "Kopia stores objects, not browsable archive directories"
                );
                None
            };
            Ok(Report {
                schema: 1,
                observed_at: now,
                filesystem: analysis::filesystem(vol.root())?,
                archive,
            })
        })?
    };
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        display(&report);
    }
    Ok(())
}

fn size(bytes: u64) -> String {
    let mut n = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB", "PiB"] {
        if n < 1024. {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{n:.2} {unit}")
            };
        }
        n /= 1024.;
    }
    format!("{n:.2} EiB")
}

fn display(report: &Report) {
    let fs = &report.filesystem;
    let percent = 100.0 * fs.available_bytes as f64 / fs.capacity_bytes as f64;
    let free = format!("{} available ({percent:.2}%)", size(fs.available_bytes));
    let color = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let free = if color {
        let code = if percent < 5.0 {
            31
        } else if percent < 10.0 {
            33
        } else {
            32
        };
        format!("\x1b[{code}m{free}\x1b[0m")
    } else {
        free
    };
    println!(
        "Filesystem    {free}  /  {} capacity",
        size(fs.capacity_bytes)
    );
    if let Some(b) = &fs.btrfs {
        println!(
            "Btrfs         {} allocated    {} used",
            size(b.allocated_bytes),
            size(b.used_bytes)
        );
        if let Some(bytes) = b.unallocated_bytes {
            println!(
                "              {} not allocated to block groups",
                size(bytes)
            );
        }
        for (label, g) in [
            ("Data", &b.data),
            ("Metadata", &b.metadata),
            ("System", &b.system),
        ] {
            if g.total_bytes == 0 {
                continue;
            }
            let ratio = 100.0 * g.used_bytes as f64 / g.total_bytes as f64;
            println!(
                "  {label:12}{:>11} / {:>11}   {ratio:6.2}%   physical allocation {}",
                size(g.used_bytes),
                size(g.total_bytes),
                size(g.disk_total)
            );
        }
    } else if fs.is_btrfs {
        println!("Btrfs         block-group details unavailable");
    }
    if let Some(a) = &report.archive {
        println!(
            "\nArchive       {} restore points, {} preserved",
            a.restore_points, a.preserved_points
        );
        println!("  Current     {} logical", size(a.current_logical_bytes));
        println!(
            "  History     {} logical (including preserved)",
            size(a.history_logical_bytes)
        );
        println!("  Unique      {} by content", size(a.unique_content_bytes));
        println!(
            "  Repeated    {} logical; not a reclaim estimate",
            size(a.repeated_logical_bytes)
        );
        if let Some(dirs) = &a.directories {
            println!("\nAll versions by directory (logical)");
            let mut sorted: Vec<_> = dirs.iter().collect();
            sorted.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
            for (name, n) in sorted {
                println!("  {:>12}  {name:?}", size(*n));
            }
        }
    }
}
