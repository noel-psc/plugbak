//! Doctor only projects the public task observation. Raw errors can contain
//! TOML source, state contents and private paths, so never forward them.
use crate::{
    config::{Config, Job, Schedule},
    jobs::Task,
    state,
    terminal::{Terminal, Tone, date_time, fit, size},
};
use anyhow::Result;
use plugbak::disk::Target;
use rustix::fs::{Access, access};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    env, io,
    path::{Component, Path},
    process::Command,
};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Level {
    Ok,
    Info,
    Warning,
    Error,
}
use Level::{Error, Info, Warning};

#[derive(Serialize)]
struct Check<'a> {
    job: Option<&'a str>,
    target: Option<&'a str>,
    at: Option<u64>,
    level: Level,
    code: &'static str,
    message: Cow<'static, str>,
    next: Option<Cow<'static, str>>,
    #[serde(skip_serializing_if = "Value::is_null")]
    data: Value,
}

impl Check<'_> {
    fn next(&mut self, action: impl Into<Cow<'static, str>>) -> &mut Self {
        self.next = Some(action.into());
        self
    }
}

#[derive(Serialize)]
struct Report<'a> {
    schema: u8,
    observed_at: u64,
    ok: bool,
    checks: Vec<Check<'a>>,
    #[serde(skip)]
    scope: Option<(&'a str, &'a str)>,
}

// The service has a fixed search path, including for directory-backed jobs.
// Its unprivileged rsync worker and physical disk probes use narrower paths.
pub(super) fn executables(
    cfg: &Config,
    physical: bool,
    kopia: bool,
    system: bool,
) -> (Vec<&'static str>, Vec<&'static str>) {
    let path = if system {
        "/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()
    } else {
        env::var_os("PATH").unwrap_or_default()
    };
    let mut required = vec![if kopia { "kopia" } else { "rsync" }];
    if physical {
        required.extend(["smartctl", "btrfs"]);
    }
    if system && !kopia {
        required.extend(["id", "setpriv"]);
    }
    let mut missing = Vec::new();
    for &tool in &required {
        let search = match tool {
            "rsync" if system => std::ffi::OsStr::new("/usr/bin:/bin"),
            "smartctl" | "btrfs" => std::ffi::OsStr::new("/usr/sbin:/usr/bin:/sbin:/bin"),
            _ => path.as_os_str(),
        };
        if !env::split_paths(search).any(|dir| {
            if !dir.is_absolute() || dir.components().any(|c| c == Component::ParentDir) {
                return false;
            }
            let file = dir.join(tool);
            !cfg.targets.values().any(|t| file.starts_with(t.path()))
                && file.is_file()
                && access(&file, Access::EXEC_OK).is_ok()
        }) {
            missing.push(tool);
        }
    }
    (required, missing)
}

impl<'a> Report<'a> {
    fn add(
        &mut self,
        level: Level,
        code: &'static str,
        message: impl Into<Cow<'static, str>>,
    ) -> &mut Check<'a> {
        self.ok &= level != Error;
        let (job, target) = self.scope.unzip();
        self.checks.push(Check {
            job,
            target,
            at: Some(self.observed_at),
            level,
            code,
            message: message.into(),
            next: None,
            data: Value::Null,
        });
        self.checks.last_mut().unwrap()
    }

    fn inspect(&mut self, task: &Task<'a>) {
        self.scope = Some((task.name, task.job.target()));
        let physical = matches!(task.target, Target::Btrfs { .. });
        let kopia = matches!(task.job, Job::Kopia { .. });
        let schedule = task.job.schedule();
        let manual = schedule == Schedule::Manual;
        self.tools(task.cfg, physical, kopia);
        if manual {
            self.add(Info, "manual", "手动任务，定时器不会执行备份或维护")
                .next(format!("接入目标后运行 plugbak run {} 备份", task.name));
        } else if physical {
            self.timer(task.name);
        } else {
            let period = if schedule == Schedule::Weekly {
                "每周"
            } else {
                "每天"
            };
            self.add(
                Info,
                "schedule",
                format!("目录任务，{period}备份，需由外部定时器触发 tick"),
            );
        }
        let Ok(status) = task.query() else {
            self.add(Error, "state_unreadable", "本机状态无法读取或解析")
                .next("保留原文件，检查状态目录的权限和 JSON 格式");
            return;
        };
        self.backup(&status, task.name, schedule);
        self.maintenance(&status, physical, task.name, manual);
        self.space(&status, kopia, task.name);
    }

    fn tools(&mut self, cfg: &Config, physical: bool, kopia: bool) {
        let (required, missing) = executables(cfg, physical, kopia, physical);
        if physical && !kopia && cfg.archive_user.as_deref().is_none_or(str::is_empty) {
            self.add(Error, "archive_user_missing", "系统归档任务缺少普通用户")
                .next("在配置中指定非 root 的 archive_user");
        }
        let check = if missing.is_empty() {
            self.add(
                Level::Ok,
                "executables",
                format!("可执行程序  {}", required.join("、")),
            )
        } else {
            self.add(
                Error,
                "executable_missing",
                format!("找不到可执行程序  {}", missing.join("、")),
            )
            .next("检查安装、执行权限和任务的 PATH")
        };
        check.data = json!({"required":required, "missing":missing});
    }

    fn timer(&mut self, job: &str) {
        let unit = format!("plugbak@{job}.timer");
        // Never run a backup executable, read an EnvironmentFile or ask for
        // authorization. The requested properties contain only unit states.
        let output = Command::new("/usr/bin/systemctl")
            .env_clear()
            .env("LC_ALL", "C")
            .env("SYSTEMD_BUS_TIMEOUT", "2s")
            .args([
                "--system",
                "--no-pager",
                "--no-ask-password",
                "show",
                "--property=LoadState,ActiveState,UnitFileState",
                "--",
                &unit,
            ])
            .output()
            .ok()
            .filter(|o| o.status.success());
        let text = output
            .as_ref()
            .and_then(|o| std::str::from_utf8(&o.stdout).ok())
            .unwrap_or_default();
        let property = |prefix| text.lines().find_map(|line| line.strip_prefix(prefix));
        let load = property("LoadState=");
        let active = property("ActiveState=");
        let enabled = property("UnitFileState=");
        let (level, code, message) = match (load, active, enabled) {
            (_, Some("failed"), _) | (Some("bad-setting" | "error"), _, _) => {
                (Error, "timer_failed", "定时器故障")
            }
            (Some("not-found"), _, _) => (Warning, "timer_missing", "未找到定时器"),
            (Some("masked"), _, _) => (Warning, "timer_masked", "定时器已屏蔽"),
            (Some("loaded"), Some("active"), Some("enabled")) => {
                (Level::Ok, "timer_active", "定时器已启动并随系统启用")
            }
            (Some("loaded"), Some("active"), _) => {
                (Warning, "timer_not_enabled", "定时器运行中，未确认开机启用")
            }
            (Some("loaded"), Some("inactive"), _) => (Warning, "timer_inactive", "定时器未运行"),
            _ => (Warning, "timer_unknown", "无法确认定时器状态"),
        };
        let check = self.add(level, code, message);
        if level != Level::Ok {
            check.next(format!("systemctl status {unit}"));
        }
        check.data = json!({"unit":unit, "load_state":load, "active_state":active, "unit_file_state":enabled});
    }

    fn backup(&mut self, status: &Value, job: &str, schedule: Schedule) {
        let now = self.observed_at;
        let since = status["since"].as_u64();
        let success = status["last_success"]["created"].as_u64();
        let attempt = status["attempted_at"].as_u64();
        let active = status["active"] == true;
        let future = [
            since,
            success,
            attempt,
            status["updated_at"].as_u64(),
            status["space_at"].as_u64(),
            status["last_drill"].as_u64(),
            status["last_scrub"].as_u64(),
            status["last_health_check"].as_u64(),
        ]
        .into_iter()
        .flatten()
        .chain(
            status["history"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|point| point["created"].as_u64()),
        )
        .max()
        .filter(|&t| t > now);
        if let Some(t) = future {
            self.add(Error, "clock_skew", "状态记录晚于本机时间")
                .next("先核对系统时间和时钟同步，保留原记录")
                .at = Some(t);
        }
        if let Some(t) = since {
            let check = self.add(Info, "since", "首次登记或使用");
            check.at = Some(t);
            if success.is_none() && t <= now {
                check.data = json!({"age_days":(now - t) / 86400});
            }
        }
        if let Some(t) = success.filter(|&t| t <= now) {
            let days = (now - t) / 86400;
            let check = self.add(
                Level::Ok,
                "backup_success",
                format!("最近备份成功，距今 {days} 天"),
            );
            check.at = Some(t);
            check.data = json!({"age_days":days});
        } else if success.is_none() && (since.is_some() || attempt.is_some()) {
            self.add(Info, "no_success", "尚无成功备份记录");
        }
        let (level, code, message) = match status["attempt"].as_str() {
            Some("running") if active => (Info, "running", "正在执行，保持连接"),
            Some("running") => (Error, "interrupted", "上次执行中断，未确认进程仍在运行"),
            Some("failed") => (Error, "attempt_failed", "最近一次尝试失败"),
            Some("waiting") => (Info, "waiting", "上次检查时等待接入目标"),
            Some("complete") => (Info, "complete", "最近一次任务已完成"),
            _ if since.is_some() => (Info, "not_started", "尚无执行记录"),
            _ => (Warning, "state_missing", "本机没有任务记录，登记情况未知"),
        };
        let check = self.add(level, code, message);
        if level == Error && schedule == Schedule::Manual {
            check.next("查看上次手动执行时的输出");
        } else if level == Error {
            check.next(format!(
                "查看上次输出或 journalctl -u plugbak@{job}.service"
            ));
        } else if code == "state_missing" {
            check.next("核对主机状态目录和目标登记情况");
        }
        if code != "state_missing" && code != "not_started" {
            check.at = attempt;
        }
        if !active && !status["pending"].is_null() {
            self.add(Warning, "pending", "备份事务尚未确认")
                .next(format!(
                    "查明原因后连接目标，运行 plugbak run {job} 核对事务"
                ));
        }
        // Desktop alert throttling must not hide an outstanding reminder.
        if let Some(reminder) = schedule.reminder_after_days()
            && let Some(start) = success.or(since).filter(|&t| t <= now)
        {
            let days = (now - start) / 86400;
            if days >= reminder {
                let level = if days >= 14 { Error } else { Warning };
                let check = self.add(level, "backup_overdue", format!("已 {days} 天没有成功备份"));
                check.data = json!({"age_days":days, "since":start, "basis":if success.is_some() {"last_success"} else {"since"}});
                if !active {
                    check.next("确认目标已接入，检查最近的任务输出和调度情况");
                }
            }
        }
    }

    fn maintenance(&mut self, status: &Value, physical: bool, job: &str, manual: bool) {
        if physical {
            if let Some(t) = status["last_health_check"].as_u64() {
                self.add(Info, "health_recorded", "上次磁盘健康检查通过").at = Some(t);
            } else {
                self.add(Info, "health_unknown", "无磁盘健康检查记录");
            }
        }
        for (field, label, recorded, due) in [
            ("last_drill", "恢复演练", "drill_recorded", "drill_due"),
            ("last_scrub", "Btrfs scrub", "scrub_recorded", "scrub_due"),
        ] {
            if field == "last_scrub" && !physical {
                continue;
            }
            let at = status[field].as_u64();
            if let Some(t) = at {
                self.add(Info, recorded, format!("上次{label}通过")).at = Some(t);
            }
            if state::due(at, self.observed_at) {
                let first = at.is_none();
                let message = if first {
                    format!("尚无{label}记录")
                } else {
                    format!("{label}已满 30 天")
                };
                let level = if first && status["last_success"].is_null() {
                    Info
                } else {
                    Warning
                };
                let check = self.add(level, due, message);
                if status["active"] != true && level == Warning {
                    if physical && !manual {
                        check.next("接入目标，检查下次定时任务的执行结果");
                    } else if field == "last_scrub" {
                        check.next("手动任务不自动执行 scrub，请另行安排 Btrfs 校验");
                    } else {
                        check.next(format!("接入目标后运行 plugbak verify {job} 做恢复演练"));
                    }
                }
            }
        }
    }

    fn space(&mut self, status: &Value, kopia: bool, job: &str) {
        let at = status["space_at"].as_u64();
        match (
            status["space_free"].as_u64(),
            status["space_total"].as_u64(),
        ) {
            (Some(free), Some(total)) if total > 0 && free <= total => {
                let low = if kopia {
                    free < 64 * 1024 * 1024 * 1024
                } else {
                    u128::from(free) * 10 < u128::from(total)
                };
                let (level, code) = if low {
                    (Warning, "space_low")
                } else {
                    (Info, "space_recorded")
                };
                let check = self.add(
                    level,
                    code,
                    format!(
                        "上次可用 {} / {}（{:.1}%）",
                        size(free),
                        size(total),
                        100.0 * free as f64 / total as f64
                    ),
                );
                check.at = at;
                check.data = json!({"available_bytes":free,"capacity_bytes":total});
                if low {
                    check.next(format!("目标已可访问时运行 plugbak analyze {job} 核实余量"));
                }
            }
            (None, None) => {
                self.add(Info, "space_unknown", "暂无空间记录");
            }
            _ => {
                self.add(Error, "space_invalid", "空间记录不完整或数值异常")
                    .next("保留原记录，检查主机状态文件")
                    .at = at;
            }
        }
    }

    fn display(&self) {
        let term = Terminal::detect();
        let count = |level| self.checks.iter().filter(|c| c.level == level).count();
        let summary = format!(
            "只读诊断  {} 项错误  {} 项提醒",
            count(Error),
            count(Warning)
        );
        println!("{}", term.paint(Tone::Strong, &fit(&summary, term.cols)));
        println!(
            "{}",
            term.paint(Tone::Muted, "仅查本机记录，未检测目标当前状态")
        );
        let mut previous = None;
        for check in &self.checks {
            let minute = check.at.map(|t| t / 60);
            if previous != Some(minute) {
                let time = check.at.map(date_time).unwrap_or_else(|| "时间未知".into());
                println!("{}", term.paint(Tone::Strong, &format!("● {time}")));
                previous = Some(minute);
            }
            let (tone, label) = match check.level {
                Level::Ok => (Tone::Good, "通过"),
                Info if check.code == "running" => (Tone::Live, "执行"),
                Info => (Tone::Muted, "记录"),
                Warning => (Tone::Warn, "提醒"),
                Error => (Tone::Error, "错误"),
            };
            print!("│  {}  ", term.paint(tone, label));
            if let (Some(job), Some(target)) = (check.job, check.target) {
                if 14 + job.len() + target.len() + check.message.width() > term.cols {
                    println!("{job} → {target}");
                    print!("│        ");
                } else {
                    print!("{job} → {target}  ");
                }
            }
            println!("{}", check.message);
            if let Some(next) = &check.next {
                println!("│        → {next}");
            }
        }
    }
}

pub fn run(config: &Path, job: Option<&str>, now: u64, json: bool) -> Result<bool> {
    let cfg = Config::load(config);
    let mut report = Report {
        schema: 1,
        observed_at: now,
        ok: true,
        checks: Vec::new(),
        scope: None,
    };
    match &cfg {
        Err(err) => {
            let message = if err.is::<io::Error>() {
                "无法读取配置文件"
            } else if err.is::<toml::de::Error>() {
                "配置格式或字段有误"
            } else {
                "配置校验失败"
            };
            let missing = err
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound);
            report
                .add(Error, "config_invalid", message)
                .next(if missing {
                    "核对 --config 路径；首次使用请以普通用户运行 plugbak init --quick"
                } else {
                    "核对配置路径、权限和任务引用，用 plugbak check-config 查看详情"
                });
        }
        Ok(cfg) => {
            report.add(Level::Ok, "config_valid", "配置校验通过");
            if let Some(name) = job {
                match Task::new(cfg, name, now) {
                    Ok(task) => report.inspect(&task),
                    Err(_) => {
                        report
                            .add(Error, "unknown_job", "配置中没有该任务")
                            .next("运行 plugbak status 查看任务名");
                    }
                }
            } else {
                for name in cfg.jobs.keys() {
                    report.inspect(&Task::new(cfg, name, now)?);
                }
            }
        }
    }
    report.checks.sort_by_key(|c| c.at);
    if json {
        serde_json::to_writer(io::stdout().lock(), &report)?;
        println!();
    } else {
        report.display();
    }
    Ok(report.ok)
}
