//! Interactive setup only prepares a host configuration. Enrollment stays separate.
mod quick;
mod welcome;

use crate::{
    config::{Config, Job, Schedule},
    devices::{self, Disk},
    terminal::{Terminal, Tone, fit, size},
    worker,
};
use anyhow::{Context, Result, bail, ensure};
use plugbak::{
    Policy, Rule, check_name, check_relative,
    disk::{Target, validate_uuid},
    rule_for, same_mount,
};
use rustix::fs::{self as sys, Mode, OFlags, ResolveFlags};
use std::{
    collections::BTreeMap,
    env, fmt,
    fs::{self, File},
    io::{self, IsTerminal, Write},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
};
pub(super) use welcome::welcome;

#[derive(Debug)]
enum Navigation {
    Back,
    Cancel,
}
impl fmt::Display for Navigation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Navigation {}

struct Dialog {
    term: Terminal,
    home: PathBuf,
    output: PathBuf,
    disks: Option<Vec<Disk>>,
    answers: Vec<String>,
    cursor: usize,
    identity: String,
}

// Replaying validated answers reconstructs the draft after :b. A changed choice
// cannot leave old target definitions or retention rules in the final file.
impl Dialog {
    fn new(home: PathBuf, output: PathBuf) -> Result<Self> {
        let mut nonce = [0u8; 8];
        openssl::rand::rand_bytes(&mut nonce)?;
        Ok(Self {
            term: Terminal::detect(),
            home,
            output,
            disks: None,
            answers: Vec::new(),
            cursor: 0,
            identity: format!("{:016x}", u64::from_be_bytes(nonce)),
        })
    }

    fn section(&self, label: &str) {
        if self.cursor == self.answers.len() {
            println!("\n{}", self.term.paint(Tone::Strong, label));
        }
    }

    fn ask<T>(
        &mut self,
        label: &str,
        default: &str,
        parse: impl Fn(&str) -> Result<T>,
    ) -> Result<T> {
        loop {
            let value = if let Some(previous) = self.answers.get(self.cursor) {
                previous.clone()
            } else {
                let hint = if default.is_empty() {
                    String::new()
                } else {
                    self.term.paint(Tone::Muted, &format!(" [{default}]"))
                };
                print!("{label}{hint} {} ", self.term.paint(Tone::Live, "›"));
                io::stdout().flush()?;
                let mut line = String::new();
                if io::stdin().read_line(&mut line)? == 0 {
                    bail!(Navigation::Cancel);
                }
                match line.trim() {
                    ":q" => bail!(Navigation::Cancel),
                    ":b" => bail!(Navigation::Back),
                    "" => default.to_owned(),
                    s if unsafe_text(s) => {
                        println!("输入中不能包含控制字符。");
                        continue;
                    }
                    s => s.to_owned(),
                }
            };
            match parse(&value) {
                Ok(answer) => {
                    if self.cursor == self.answers.len() {
                        self.answers.push(value);
                    }
                    self.cursor += 1;
                    return Ok(answer);
                }
                Err(e) => {
                    self.answers.truncate(self.cursor);
                    println!("{}", self.term.paint(Tone::Warn, &format!("  {e}")));
                }
            }
        }
    }

    fn yes(&mut self, label: &str) -> Result<bool> {
        self.ask(label, "n", |s| match s.to_ascii_lowercase().as_str() {
            "y" | "yes" | "是" => Ok(true),
            "n" | "no" | "否" => Ok(false),
            _ => bail!("请输入 y 或 n。"),
        })
    }

    fn select(&mut self, label: &str, default: &str, count: usize) -> Result<usize> {
        self.ask(label, default, |s| {
            s.parse::<usize>()
                .ok()
                .filter(|n| (1..=count).contains(n))
                .with_context(|| format!("请输入 1 到 {count} 之间的数字。"))
        })
    }

    fn name<T>(&mut self, label: &str, base: &str, used: &BTreeMap<String, T>) -> Result<String> {
        let mut default = base.to_string();
        for n in 2.. {
            if !used.contains_key(&default) {
                break;
            }
            default = format!("{base}-{n}");
        }
        self.ask(label, &default, |s| {
            check_name(s).context(
                "名称以英文字母或数字开头，只用字母、数字、短横线和下划线，最多 80 个字符。",
            )?;
            ensure!(!used.contains_key(s), "名称已使用，请换一个。");
            Ok(s.to_owned())
        })
    }

    fn device(&mut self, targets: &BTreeMap<String, Target>) -> Result<String> {
        if self.disks.is_none() {
            match devices::discover() {
                Ok(disks) => self.disks = Some(disks),
                Err(error) => {
                    println!("无法列出设备：{error}。可选择手动填写 UUID。");
                    bail!(Navigation::Back);
                }
            }
        }
        let choices: Vec<_> = self
            .disks
            .as_ref()
            .unwrap()
            .iter()
            .filter(|d| !has_uuid(targets, &d.uuid))
            .collect();
        if choices.is_empty() {
            println!("没有可选的 Btrfs 设备。请接入后重试，或选 3 手动填写 UUID。");
            self.disks = None;
            bail!(Navigation::Back);
        }
        let mut menu = String::from("候选设备（请核对设备名、容量和 UUID）\n");
        let mut ids = Vec::new();
        for (i, d) in choices.iter().enumerate() {
            menu.push_str(&format!(
                "  {}  {}  {}  {}\n     {}\n",
                i + 1,
                d.path,
                size(d.bytes),
                fit(&d.label, 24),
                d.uuid
            ));
            ids.push(d.uuid.clone());
        }
        menu.push_str("设备编号");
        let n = self.select(&menu, "", ids.len())?;
        Ok(ids.swap_remove(n - 1))
    }

    fn target(&mut self, cfg: &mut Config, archive: bool, quick_rules: &[Rule]) -> Result<String> {
        let targets = &mut cfg.targets;
        let quick = !quick_rules.is_empty();
        self.section(if quick {
            "2 / 2  备份到哪里 · media\n本地目录仅手动，Btrfs 每天"
        } else {
            "2 / 4  备份到哪里"
        });
        let mut menu = String::from(
            "  1  本地目录，适合试用\n  2  从已连接的 Btrfs 设备中选择\n  3  手动填写 Btrfs UUID，不扫描设备\n",
        );
        for (i, (name, disk)) in targets.iter().enumerate() {
            menu.push_str(&format!(
                "  {}  复用 {name}  {}\n",
                i + 4,
                disk.path().display()
            ));
        }
        menu.push_str("目标类型");
        let choice = self.select(&menu, if quick { "" } else { "1" }, targets.len() + 3)?;
        if choice >= 4 {
            return Ok(targets.keys().nth(choice - 4).unwrap().clone());
        }
        let selected = if choice == 2 {
            Some(self.device(targets)?)
        } else {
            None
        };
        let key = if quick {
            "media".to_owned()
        } else {
            self.name("目标名", if archive { "media" } else { "system" }, targets)?
        };
        let uuid = match choice {
            2 => selected,
            3 => Some(self.ask("文件系统 UUID（不是 PARTUUID）", "", |s| {
                let uuid = s.to_ascii_lowercase();
                validate_uuid(&uuid)
                    .context("需要完整的 Btrfs UUID，例如 8-4-4-4-12 位十六进制数。")?;
                ensure!(
                    !has_uuid(targets, &uuid),
                    "已经登记到草稿中，请返回并复用已有目标。"
                );
                Ok(uuid)
            })?),
            _ => None,
        };
        let home = self.home.clone();
        let output = self.output.clone();
        let (label, default) = if uuid.is_some() {
            (
                "已存在的挂载目录",
                if quick {
                    ""
                } else if archive {
                    "/mnt/archive"
                } else {
                    "/mnt/backup"
                },
            )
        } else {
            ("已存在的目标目录", "")
        };
        let path = self.ask(label, default, |s| {
            let p = real_dir(s, &home)?;
            ensure!(p.parent().is_some(), "不能将系统根目录用作目标。");
            ensure!(
                !output.starts_with(&p),
                "配置应保存在目标之外。请更换目录或用 --config 指定其他位置。"
            );
            ensure!(
                !targets.values().any(|t| overlap(&p, t.path())),
                "目标目录重叠。共用一块盘时请返回并复用原目标。"
            );
            ensure!(
                !overlaps_archive(&p, &home, quick_rules),
                "归档目录与备份目标不能互相包含。"
            );
            for job in cfg.jobs.values() {
                match job {
                    Job::Archive { source, rules, .. } => ensure!(
                        !overlaps_archive(&p, source, rules),
                        "目标不能与其他任务的归档来源重叠。"
                    ),
                    Job::Kopia { source, config, .. } => ensure!(
                        !config.starts_with(&p) && !source.starts_with(&p),
                        "目标不能包含其他任务的来源或 Kopia 配置。"
                    ),
                }
            }
            if uuid.is_none() {
                ensure!(
                    !p.join(".plugbak-id").try_exists()? && !p.join("PlugBak").try_exists()?,
                    "目录中已有 PlugBak 数据。请使用原配置，或换一个新目录。"
                );
            }
            Ok(p)
        })?;
        let id = format!("pb-{}-{}", self.identity, targets.len() + 1);
        let target = match uuid {
            Some(uuid) => Target::Btrfs { path, uuid, id },
            None => Target::Directory { path, id },
        };
        target.validate()?;
        targets.insert(key.clone(), target);
        Ok(key)
    }

    fn rules(&mut self, source: &Path, targets: &BTreeMap<String, Target>) -> Result<Vec<Rule>> {
        let mut rules = vec![];
        loop {
            let question = if rules.is_empty() {
                "归档子目录（例如 Documents）"
            } else {
                "下一个子目录（回车结束）"
            };
            let path = self.ask(question, "", |s| {
                if s.is_empty() && !rules.is_empty() {
                    return Ok(None);
                }
                let path = relative(s, source)?;
                ensure!(
                    !rules.iter().any(|r: &Rule| r.path == path),
                    "这个目录已有规则。"
                );
                let full = source.join(&path);
                ensure!(
                    !targets.values().any(|t| overlap(&full, t.path())),
                    "归档目录与备份目标不能互相包含。"
                );
                Ok(Some(path))
            })?;
            let Some(path) = path else { break };
            let can_exclude = matches!(rule_for(&rules,&path),Some(p) if *p!=Policy::Exclude);
            let full = source.join(&path);
            let available = full.is_dir()
                && full.canonicalize().is_ok_and(|p| p == full)
                && same_mount(source, &full).is_ok();
            if !available && !can_exclude {
                println!("该子目录不存在，或经过了符号链接、其他挂载。请重新选择。");
                bail!(Navigation::Back);
            }
            let mode = if !available {
                self.ask(
                    "该路径不可作为来源。输入 4 排除，或 :b 换目录",
                    "",
                    |s| {
                        ensure!(s == "4", "输入 4 排除，或 :b 换目录。");
                        Ok(4)
                    },
                )?
            } else {
                let excluded = if can_exclude {
                    "  4  排除这个子目录\n"
                } else {
                    ""
                };
                self.select(&format!("  1  永久归档，保留所有版本\n  2  删除保护，永久保留删除前的最后一版\n  3  限期快照，过期后允许清理\n{excluded}保留方式"),"1",if can_exclude {4}else{3})?
            };
            let policy = match mode {
                1 => Policy::Archive,
                2 | 3 => {
                    let days = self.ask(
                        "历史保留天数",
                        if mode == 2 { "90" } else { "30" },
                        |s| {
                            s.parse::<u32>()
                                .ok()
                                .filter(|n| *n > 0)
                                .context("请填写正整数天数。")
                        },
                    )?;
                    if mode == 2 {
                        Policy::Preserve { days }
                    } else {
                        Policy::Snapshot { days }
                    }
                }
                _ => Policy::Exclude,
            };
            rules.push(Rule { path, policy });
        }
        Ok(rules)
    }

    fn add_job(&mut self, cfg: &mut Config) -> Result<()> {
        self.section("1 / 4  要备份什么");
        let archive = self.select(
            "  1  资料归档，直接浏览和恢复\n  2  Kopia 快照，使用已有的本地仓库\n备份方式",
            "1",
            2,
        )? == 1;
        let name = self.name(
            "任务名",
            if archive { "personal" } else { "system" },
            &cfg.jobs,
        )?;
        let target = self.target(cfg, archive, &[])?;
        let physical = matches!(cfg.targets[&target], Target::Btrfs { .. });
        let home = self.home.clone();
        self.section("3 / 4  选择来源");
        let default = if archive {
            home.to_str().unwrap_or_default()
        } else {
            "/"
        };
        let source = self.ask("来源根目录", default, |s| {
            let p = real_dir(s, &home)?;
            ensure!(
                !cfg.targets.values().any(|t| p.starts_with(t.path())),
                "来源不能位于备份目标内。"
            );
            Ok(p)
        })?;
        let job = if archive {
            let rules = self.rules(&source, &cfg.targets)?;
            Job::Archive {
                source,
                target,
                rules,
                schedule: self.schedule(physical)?,
            }
        } else {
            let output = self.output.clone();
            let config = self.ask(
                "Kopia 配置文件路径（不要输入密码）",
                if physical {
                    "/root/.config/kopia/repository.config"
                } else {
                    "~/.config/kopia/repository.config"
                },
                |s| {
                    ensure!(
                        s.starts_with('/') || s.starts_with("~/"),
                        "请输入绝对路径或 ~/ 开头的路径。"
                    );
                    let p = absolute(s, &home)?;
                    ensure!(
                        p.file_name().is_some()
                            && p != output
                            && !cfg.targets.values().any(|t| p.starts_with(t.path())),
                        "配置文件应保存在目标之外。"
                    );
                    Ok(p)
                },
            )?;
            let sample = self.ask(
                "恢复演练样本（相对于来源的稳定文件）",
                if source == Path::new("/") {
                    "etc/hostname"
                } else {
                    ""
                },
                |s| {
                    let rel = relative(s, &source)?;
                    let full = source.join(&rel);
                    ensure!(
                        full.is_file() && full.canonicalize()? == full,
                        "请指定一个已存在的普通文件，不使用符号链接。"
                    );
                    Ok(rel)
                },
            )?;
            Job::Kopia {
                source,
                target,
                config,
                sample,
                schedule: self.schedule(physical)?,
            }
        };
        cfg.jobs.insert(name, job);
        Ok(())
    }

    fn schedule(&mut self, physical: bool) -> Result<Schedule> {
        self.section("4 / 4  何时备份");
        Ok(
            match self.select(
                "  1  每天    2  每周    3  仅手动\n频率（自动计划需另行启用定时器）",
                if physical { "1" } else { "3" },
                3,
            )? {
                1 => Schedule::Daily,
                2 => Schedule::Weekly,
                _ => Schedule::Manual,
            },
        )
    }

    fn collect(&mut self, choices: &[Rule]) -> Result<Config> {
        let mut cfg = Config {
            targets: BTreeMap::new(),
            jobs: BTreeMap::new(),
            state_dir: PathBuf::new(),
            archive_user: None,
            notify_user: None,
        };
        if let Some(rules) = self.quick_rules(choices)? {
            let target = self.target(&mut cfg, true, &rules)?;
            let schedule = match cfg.targets[&target] {
                Target::Btrfs { .. } => Schedule::Daily,
                Target::Directory { .. } => Schedule::Manual,
            };
            cfg.jobs.insert(
                "personal".to_owned(),
                Job::Archive {
                    source: self.home.clone(),
                    target,
                    rules,
                    schedule,
                },
            );
        } else {
            loop {
                self.add_job(&mut cfg)?;
                if !self.yes("再添加一个任务？(y/n)")? {
                    break;
                }
            }
        }
        let automatic = cfg.jobs.values().any(|j| j.schedule() != Schedule::Manual);
        let system = automatic
            || cfg
                .targets
                .values()
                .any(|t| matches!(t, Target::Btrfs { .. }));
        let home = self.home.clone();
        self.section("主机设置");
        let self_output = self.output.clone();
        cfg.state_dir = self.ask(
            "状态目录",
            if system {
                "/var/lib/plugbak"
            } else {
                "~/.local/state/plugbak"
            },
            |s| {
                let p = absolute(s, &home)?;
                ensure!(p.parent().is_some(), "需要独立的状态目录。");
                ensure!(p != self_output, "状态目录与输出配置文件不能使用同一路径。");
                if p.try_exists()? {
                    ensure!(
                        p.is_dir() && p.canonicalize()? == p,
                        "已存在的状态路径必须是实际目录。"
                    );
                }
                ensure!(
                    !cfg.targets.values().any(|t| overlap(&p, t.path())),
                    "状态目录不能与目标重叠。"
                );
                for job in cfg.jobs.values() {
                    if let Job::Archive { source, rules, .. } = job {
                        ensure!(
                            !overlaps_archive(&p, source, rules),
                            "状态目录不能与归档来源重叠。"
                        );
                    }
                }
                Ok(p)
            },
        )?;
        let user = env::var("USER")
            .ok()
            .filter(|s| s != "root" && !unsafe_text(s))
            .unwrap_or_default();
        if system && cfg.jobs.values().any(|j| matches!(j, Job::Archive { .. })) {
            cfg.archive_user = Some(self.ask("执行归档的普通用户", &user, account)?);
        }
        if automatic {
            cfg.notify_user = self.ask(
                "接收桌面通知的用户（- 关闭）",
                if user.is_empty() { "-" } else { &user },
                |s| {
                    if s == "-" {
                        Ok(None)
                    } else {
                        account(s).map(Some)
                    }
                },
            )?;
        }
        cfg.validate()?;
        Ok(cfg)
    }

    fn preview(&mut self, dry_run: bool, choices: &[Rule]) -> Result<(Config, String)> {
        let cfg = self.collect(choices)?;
        let text = toml::to_string_pretty(&cfg)?;
        // Check the exact serialization, through the same parser as check-config.
        let checked = Config::parse(&text)?;
        self.section("保存前核对");
        for (name, job) in &checked.jobs {
            let schedule = match job.schedule() {
                Schedule::Daily => "每天",
                Schedule::Weekly => "每周",
                Schedule::Manual => "仅手动",
            };
            let target = &checked.targets[job.target()];
            println!(
                "\n  {}  {}    {}",
                self.term.paint(Tone::Live, name),
                if matches!(job, Job::Archive { .. }) {
                    "资料归档"
                } else {
                    "Kopia 快照"
                },
                schedule
            );
            println!("  目标  {}  {}", job.target(), target.path().display());
            if let Target::Btrfs { uuid, .. } = target {
                println!("  UUID  {uuid}");
            }
            match job {
                Job::Archive { source, rules, .. } => {
                    println!("  来源  {}", source.display());
                    for rule in rules {
                        let policy = policy_label(&rule.policy);
                        println!("    {}  ·  {policy}", rule.path.display());
                    }
                }
                Job::Kopia {
                    source,
                    config,
                    sample,
                    ..
                } => {
                    println!(
                        "  来源  {}\n  仓库配置  {}\n  演练样本  {}",
                        source.display(),
                        config.display(),
                        sample.display()
                    );
                    println!("  请另行核对 Kopia 排除规则，避免把仓库自身纳入快照。");
                }
            }
        }
        println!("\n  状态目录  {}", checked.state_dir.display());
        if let Some(user) = &checked.archive_user {
            println!("  归档用户  {user}");
        }
        println!(
            "  桌面通知  {}",
            checked.notify_user.as_deref().unwrap_or("关闭")
        );
        if dry_run {
            println!("\n仅预览，不写入文件。\n\n{text}");
        } else {
            println!("  配置文件  {}\n", self.output.display());
            if !self.yes("确认保存？(y/n)")? {
                bail!(Navigation::Cancel);
            }
        }
        Ok((checked, text))
    }
}

fn policy_label(policy: &Policy) -> String {
    match policy {
        Policy::Archive => "永久归档，保留所有版本".into(),
        Policy::Preserve { days } => format!("修改历史 {days} 天，永久保留删除前最后一版"),
        Policy::Snapshot { days } => format!("快照 {days} 天，过期可清理"),
        Policy::Exclude => "排除".into(),
    }
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn unsafe_text(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_control() || matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
}
fn account(s: &str) -> Result<String> {
    ensure!(!s.is_empty() && !s.starts_with('-'), "请输入普通用户名。");
    worker::uid(s).context("账户不存在或不是普通用户。")?;
    Ok(s.to_owned())
}
fn has_uuid(targets: &BTreeMap<String, Target>, id: &str) -> bool {
    targets
        .values()
        .any(|t| matches!(t,Target::Btrfs{uuid,..} if uuid==id))
}
fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}
fn overlaps_archive(path: &Path, source: &Path, rules: &[Rule]) -> bool {
    rules.iter().any(|r| overlap(path, &source.join(&r.path)))
}
fn absolute(s: &str, home: &Path) -> Result<PathBuf> {
    ensure!(!s.is_empty(), "请填写路径。");
    let p = if let Ok(tail) = Path::new(s).strip_prefix("~") {
        home.join(tail)
    } else {
        std::path::absolute(s)?
    };
    ensure!(
        p.is_absolute()
            && !p
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
        "路径不能包含 .."
    );
    Ok(p)
}
fn real_dir(s: &str, home: &Path) -> Result<PathBuf> {
    let path = absolute(s, home)?;
    ensure!(
        path.is_dir() && path.canonicalize()? == path,
        "请选择已存在且不经过符号链接的目录。"
    );
    Ok(path)
}
fn relative(s: &str, source: &Path) -> Result<PathBuf> {
    let path = Path::new(s.trim_end_matches('/'));
    let rel = if path.is_absolute() {
        path.strip_prefix(source)
            .context("目录必须位于来源根目录下。")?
    } else {
        path
    };
    check_relative(rel).context("请输入根目录下的相对路径，不含 . 或 ..。")?;
    Ok(rel.to_owned())
}

struct Destination {
    dir: File,
    pinned: PathBuf,
}

impl Destination {
    fn open(path: &Path) -> Result<Self> {
        let filename = path.file_name().context("需要指定文件名。")?;
        let parent = path.parent().context("缺少配置文件的父目录。")?;
        let dir = File::from(
            sys::openat2(
                sys::CWD,
                parent,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )
            .context("配置文件的父目录必须存在且不能经过符号链接。")?,
        );
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(filename);
        match pinned.symlink_metadata() {
            Ok(_) => bail!("配置文件已存在，拒绝覆盖。请用 --config 指定新路径。"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self { dir, pinned }),
            Err(e) => Err(e.into()),
        }
    }

    fn save(self, text: &str) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(self.pinned.parent().unwrap())?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        tmp.write_all(text.as_bytes())?;
        tmp.as_file().sync_all()?;
        // No check-then-truncate race if another process saved during the dialog.
        tmp.persist_noclobber(&self.pinned)
            .context("无法保存配置，不会替换已有文件。")?;
        self.dir
            .sync_all()
            .context("已写入配置，但目录同步失败，请检查文件。")?;
        Ok(())
    }
}

fn home_dir() -> Result<PathBuf> {
    env::var("HOME")
        .ok()
        .filter(|s| Path::new(s).is_absolute() && !unsafe_text(s))
        .map(PathBuf::from)
        .context("HOME 不是有效的绝对路径。")
}

pub fn run(output: PathBuf, dry_run: bool, quick: bool) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "请在交互终端运行 plugbak init。自动化配置可使用 config.example.toml 和 check-config。"
    );
    ensure!(
        !rustix::process::geteuid().is_root(),
        "请使用普通用户运行 init，安装和登记是独立步骤。"
    );
    let home = home_dir()?;
    let output = std::path::absolute(output)?;
    let name = output
        .to_str()
        .filter(|s| !unsafe_text(s))
        .context("配置文件路径需使用可显示的 UTF-8 字符。")?;
    check_relative(output.strip_prefix("/")?).context("请明确指定配置文件路径，不要使用 ..。")?;
    let destination = if dry_run {
        None
    } else {
        Some(Destination::open(&output)?)
    };
    let mut ui = Dialog::new(home, output.clone())?;
    println!(
        "{}  只生成配置，不登记、不挂盘、不启动备份。",
        ui.term.paint(Tone::Strong, "PlugBak")
    );
    println!(
        "{}",
        ui.term
            .paint(Tone::Muted, "回车接受默认值    :b 上一问    :q 取消")
    );
    // Keep numbering stable when replaying answers after :b.
    let choices = if quick {
        let choices = quick::discover(&ui.home);
        if choices.is_empty() {
            println!("未找到可推荐的常用目录，已转入自定义设置。请自行指定来源。");
        }
        choices
    } else {
        Vec::new()
    };
    let (config, text) = loop {
        ui.cursor = 0;
        match ui.preview(dry_run, &choices) {
            Ok(text) => break text,
            Err(e) => match e.downcast_ref::<Navigation>() {
                Some(Navigation::Back) => {
                    ui.answers.pop();
                }
                Some(Navigation::Cancel) => {
                    println!("已取消，未写入文件。");
                    return Ok(());
                }
                None => return Err(e),
            },
        }
    };
    if let Some(dest) = destination {
        dest.save(&text)?;
        println!("{}  {name}  (0600)", ui.term.paint(Tone::Good, "已保存"));
        let quoted = shell_quote(name);
        println!("已通过配置校验，尚未登记目标或启动备份。");
        let automatic = config
            .jobs
            .values()
            .any(|j| j.schedule() != Schedule::Manual);
        if automatic
            || config
                .targets
                .values()
                .any(|t| matches!(t, Target::Btrfs { .. }))
        {
            let exe = env::current_exe().context("配置已保存，但无法确定当前程序路径。")?;
            let exe = exe
                .to_str()
                .filter(|s| !unsafe_text(s))
                .context("配置已保存，但无法安全显示当前程序路径。")?;
            println!("先安装当前程序和这份配置：");
            println!("  sudo {} install --config {quoted}", shell_quote(exe));
            println!("安装后核对目标，逐个登记并手动验证备份：");
            for key in config.targets.keys() {
                println!("  sudo /usr/local/bin/plugbak enroll {key}");
            }
            if automatic {
                println!("验证通过后，还需另行启用对应任务的定时器。");
            }
        } else {
            let cmd = format!("plugbak --config {quoted}");
            println!("核对目标后，可手动登记并首次备份：");
            for key in config.targets.keys() {
                println!("  {cmd} enroll {key}");
            }
            for job in config.jobs.keys() {
                println!("  {cmd} run {job}");
            }
        }
    }
    Ok(())
}
