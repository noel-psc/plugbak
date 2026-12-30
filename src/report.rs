use crate::{
    config::{Config, Job},
    terminal::{Terminal, Tone, fit, size},
    worker::{self, Action},
};
use anyhow::{Context, Result, ensure};
use plugbak::analysis::{self, ArchiveSummary, Filesystem};
use serde::Serialize;
use std::path::Path;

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
                    worker::perform(&cfg, vol, name, now, Action::Analyze { by_directory }, None)?;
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

fn display(report: &Report) {
    let term = Terminal::detect();
    let fs = &report.filesystem;
    let percent = 100.0 * fs.available_bytes as f64 / fs.capacity_bytes as f64;
    let tone = if percent < 5.0 {
        Tone::Error
    } else if percent < 10.0 {
        Tone::Warn
    } else {
        Tone::Good
    };
    let free = term.paint(
        tone,
        &format!("{} 可用 ({percent:.2}%)", size(fs.available_bytes)),
    );
    if term.cols < 55 {
        println!("{free}\n总容量  {}", size(fs.capacity_bytes));
    } else {
        println!("文件系统  {free}  /  {} 总容量", size(fs.capacity_bytes));
    }
    if let Some(b) = &fs.btrfs {
        println!(
            "{}  已分配 {}  已用 {}",
            term.paint(Tone::Strong, "Btrfs"),
            size(b.allocated_bytes),
            size(b.used_bytes)
        );
        if let Some(bytes) = b.unallocated_bytes {
            println!("       未分配给块组 {}", size(bytes));
        }
        for (label, g) in [
            ("数据  ", &b.data),
            ("元数据", &b.metadata),
            ("系统  ", &b.system),
        ] {
            if g.total_bytes == 0 {
                continue;
            }
            let ratio = 100.0 * g.used_bytes as f64 / g.total_bytes as f64;
            if term.cols >= 70 {
                println!(
                    "  {label}  {:>11} / {:>11}  {ratio:6.2}%   物理分配 {}",
                    size(g.used_bytes),
                    size(g.total_bytes),
                    size(g.disk_total)
                );
            } else {
                println!("  {label}  {ratio:6.2}%  物理 {}", size(g.disk_total));
            }
        }
    } else if fs.is_btrfs {
        println!("Btrfs  无法读取块组明细");
    }
    if let Some(a) = &report.archive {
        println!(
            "\n{}  {} 个恢复点，{} 个保全版本",
            term.paint(Tone::Strong, "归档"),
            a.restore_points,
            a.preserved_points
        );
        for (label, value) in [
            ("当前版本", a.current_logical_bytes),
            ("历史版本", a.history_logical_bytes),
            ("唯一内容", a.unique_content_bytes),
            ("重复内容", a.repeated_logical_bytes),
        ] {
            println!("  {label}  {:>11}", size(value));
        }
        println!(
            "{}",
            term.paint(Tone::Muted, "重复逻辑大小不等于可回收空间。")
        );
        if let Some(dirs) = &a.directories {
            println!("\n全部版本按目录统计（逻辑大小）");
            let mut sorted: Vec<_> = dirs.iter().collect();
            sorted.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
            for (name, n) in sorted {
                println!(
                    "  {:>12}  {}",
                    size(*n),
                    fit(name, term.cols.saturating_sub(17))
                );
            }
        }
    }
}
