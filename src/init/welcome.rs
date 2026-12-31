//! Only a bare, interactive invocation without a system configuration enters here.
use super::{Dialog, Navigation, absolute, home_dir, run};
use crate::{DRAFT, SYSTEM_CONFIG, config::Config, report, terminal::Tone, views};
use anyhow::{Context, Result, ensure};
use std::{io, path::Path};

pub(crate) fn welcome(now: u64) -> Result<()> {
    let mut ui = Dialog::new(home_dir()?, std::path::absolute(DRAFT)?)?;
    let has_draft = match ui.output.symlink_metadata() {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    println!("{}  还没有系统配置", ui.term.paint(Tone::Strong, "PlugBak"));
    if has_draft {
        println!("当前目录已有 {DRAFT}，不会自动读取或覆盖。");
    }
    loop {
        ui.answers.clear();
        ui.cursor = 0;
        match choose(&mut ui, has_draft, now) {
            Err(e) => match e.downcast_ref::<Navigation>() {
                Some(Navigation::Back) => continue,
                Some(Navigation::Cancel) => return Ok(()),
                None => return Err(e),
            },
            Ok(()) => return Ok(()),
        }
    }
}

fn choose(ui: &mut Dialog, has_draft: bool, now: u64) -> Result<()> {
    let choice = ui.select(
        "\n  1  快速配置，推荐常用资料目录\n  2  自定义配置，归档或 Kopia 快照\n  3  查看已有配置的备份状态\n  4  查看主目录所在磁盘的空间\n\n选择（:q 退出）",
        if has_draft { "" } else { "1" },
        4,
    )?;
    let home = ui.home.clone();
    match choice {
        1 | 2 => {
            let output = if has_draft {
                ui.ask("新配置文件路径（:b 返回）", "", |s| {
                    let path = absolute(s, &home)?;
                    ensure!(!path.try_exists()?, "文件已存在，请换一个路径。");
                    Ok(path)
                })?
            } else {
                ui.output.clone()
            };
            run(output, false, choice == 1)
        }
        3 => {
            let cfg = ui.ask(
                "可信配置文件路径（:b 返回）",
                if has_draft { DRAFT } else { "" },
                |s| {
                    let path = absolute(s, &home)?;
                    ensure!(path.is_file(), "请选择已有的配置文件。");
                    Config::load(&path).map_err(|_| {
                        anyhow::anyhow!(
                            "配置不可用，请用 plugbak --config 文件路径 check-config 核对。"
                        )
                    })
                },
            )?;
            let status = views::query(&cfg, None, now).context("无法读取本机任务状态")?;
            views::status(&status, true, now);
            Ok(())
        }
        _ => report::show(
            Path::new(SYSTEM_CONFIG),
            None,
            Some(&home),
            false,
            false,
            now,
        ),
    }
}
