use crate::{
    config::{Config, Job, Schedule},
    live::{self, Recorder},
    state::{self, Attempt, Mount, Point, Status},
    worker::{self, Action},
};
use anyhow::{Context, Result, bail, ensure};
use plugbak::{
    archive::{new_run_id, space},
    disk::{Target, Volume},
    fault,
    progress::Phase,
};
use serde_json::{Value, json};
use std::{
    fs::File,
    path::{Path, PathBuf},
    process::Command,
};

fn sync(volume: &Volume) -> Result<()> {
    volume.check()?;
    fault("target-sync")?;
    rustix::fs::syncfs(File::open(volume.root())?)?;
    volume.check()
}

fn notify(cfg: &Config, message: &str, urgent: bool) {
    eprintln!("{message}");
    let Some(user) = &cfg.notify_user else {
        return;
    };
    let Ok(uid) = worker::uid(user) else {
        return;
    };
    let runtime = format!("/run/user/{uid}");
    if !Path::new(&runtime).join("bus").exists() {
        return;
    }
    let caller = rustix::process::geteuid();
    let mut command = Command::new("timeout");
    command.arg("5");
    if caller.is_root() {
        command.args(["runuser", "-u", user, "--"]);
    } else if caller.as_raw() != uid {
        return;
    }
    // The desktop session must never receive repository secrets.
    let _ = command
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/bin")
        .arg("env")
        .arg(format!("XDG_RUNTIME_DIR={runtime}"))
        .arg(format!("DBUS_SESSION_BUS_ADDRESS=unix:path={runtime}/bus"))
        .args([
            "notify-send",
            "-u",
            if urgent { "critical" } else { "normal" },
            "PlugBak",
            message,
        ])
        .status();
}

pub fn enroll(cfg: &Config, key: &str, now: u64) -> Result<Value> {
    let target = cfg.targets.get(key).context("unknown target")?;
    let jobs: Vec<_> = cfg.jobs.iter().filter(|(_, j)| j.target() == key).collect();
    ensure!(!jobs.is_empty(), "target has no jobs");
    target
        .mounted(true, |vol| {
            for (_, job) in &jobs {
                if let Some(k) = job.kopia() {
                    k.enroll(vol)?;
                }
            }
            if let Some((name, _)) = jobs.iter().find(|(_, j)| matches!(j, Job::Archive { .. })) {
                worker::perform(cfg, vol, name, now, Action::Enroll, None)?;
            }
            sync(vol)
        })?
        .context("target offline; enrollment requires a connected device")?;
    // Failed enrollment must not start the overdue timer.
    for (name, _) in jobs {
        let path = state::path(&cfg.state_dir, name, target.id());
        let _lease = state::lock(&path)?;
        let mut s = Status::read(&path)?;
        s.since.get_or_insert(now);
        s.save(&path)?;
    }
    Ok(json!({"enrolled":key}))
}

pub struct Task<'a> {
    pub cfg: &'a Config,
    pub name: &'a str,
    pub job: &'a Job,
    pub target: &'a Target,
    pub now: u64,
    pub path: PathBuf,
}

impl<'a> Task<'a> {
    pub fn new(cfg: &'a Config, name: &'a str, now: u64) -> Result<Self> {
        let (job, target) = cfg.job(name)?;
        Ok(Self {
            cfg,
            name,
            job,
            target,
            now,
            path: state::path(&cfg.state_dir, name, target.id()),
        })
    }

    pub fn query(&self) -> Result<Value> {
        let s = Status::read(&self.path)?;
        let observation = if s.attempt == Attempt::Running {
            live::current(&self.path, s.attempted_at)
        } else {
            None
        };
        let mut public = serde_json::to_value(s)?;
        public["engine"] = match self.job {
            Job::Kopia { .. } => "Kopia",
            Job::Archive { .. } => "rsync",
        }
        .into();
        public["active"] = observation.is_some().into();
        public["progress"] = Value::Null;
        if let Some((progress, updated)) = observation {
            public["phase"] = serde_json::to_value(progress.phase)?;
            public["progress"] = serde_json::to_value(&progress)?;
            if matches!(progress.phase, Phase::Copying | Phase::Scrub) {
                public["progress"]["eta_seconds"] = progress.eta_seconds().into();
            }
            public["updated_at"] = updated.into();
        }
        public["job"] = self.name.into();
        public["target"] = self.job.target().into();
        public["schedule"] = serde_json::to_value(self.job.schedule())?;
        public["schema"] = 1.into();
        Ok(public)
    }

    pub fn restore(&self, id: &str, relative: &Path, output: &Path) -> Result<Value> {
        plugbak::check_name(id)?;
        plugbak::check_relative(relative)?;
        let output = std::path::absolute(output)?;
        self.target
            .mounted(false, |vol| {
                let dir = output
                    .parent()
                    .context("missing restore parent")?
                    .canonicalize()?;
                ensure!(
                    !dir.starts_with(vol.root().canonicalize()?),
                    "restore outside the backup target"
                );
                if let Some(k) = self.job.kopia() {
                    k.restore(vol, id, relative, &output)?;
                } else {
                    worker::perform(
                        self.cfg,
                        vol,
                        self.name,
                        self.now,
                        Action::Restore {
                            id: id.into(),
                            relative: relative.to_owned(),
                            output,
                        },
                        None,
                    )?;
                }
                vol.check()?;
                Ok(json!({"restored_from":id}))
            })?
            .context("target offline")
    }

    pub fn review(&self) -> Result<Value> {
        ensure!(
            matches!(self.job, Job::Archive { .. }),
            "Kopia manages its own retention"
        );
        let s = Status::read(&self.path)?;
        self.target.inspect(|vol| self.cleanup_plan(vol, s, None))
    }

    pub fn clean(&self, confirmation: Option<String>) -> Result<Value> {
        ensure!(
            matches!(self.job, Job::Archive { .. }),
            "Kopia manages its own retention"
        );
        let preview = confirmation.is_none();
        let _lease = if preview {
            None
        } else {
            Some(state::lock(&self.path)?)
        };
        let s = Status::read(&self.path)?;
        self.target
            .mounted(false, |vol| self.cleanup_plan(vol, s, confirmation))?
            .context("target offline")
    }

    fn cleanup_plan(
        &self,
        vol: &Volume,
        mut s: Status,
        confirmation: Option<String>,
    ) -> Result<Value> {
        let apply = confirmation.is_some();
        if apply {
            vol.health()?;
        }
        let out = worker::perform(
            self.cfg,
            vol,
            self.name,
            self.now,
            Action::Clean {
                confirmation,
                acknowledged: s.last_success.as_ref().map(|p| p.id.clone()),
            },
            None,
        )?;
        if apply {
            sync(vol)?;
            s.history = out.history;
            s.save(&self.path)?;
        }
        out.plan.context("missing cleanup report")
    }

    fn backup(&self, vol: &Volume, s: &mut Status, live: &mut Recorder) -> Result<()> {
        if s.pending.is_none() {
            s.pending = Some(new_run_id()?);
            s.save(&self.path)?;
        }
        let id = s.pending.clone().context("missing transaction id")?;
        let point = if let Some(k) = self.job.kopia() {
            let capacity = space(vol.root(), 0)?;
            ensure!(
                capacity.available >= 64 * 1024 * 1024 * 1024,
                "Kopia requires 64 GiB available"
            );
            live.stage(Phase::Kopia);
            let committed = k.backup(vol, &id)?;
            Point {
                id: committed.id,
                created: committed.created,
                preserved: false,
            }
        } else {
            let action = Action::Backup {
                id,
                acknowledged: s.last_success.as_ref().map(|p| p.id.clone()),
            };
            let out = worker::perform(self.cfg, vol, self.name, self.now, action, Some(live))?;
            let p = out
                .point
                .context("archive worker did not return a restore point")?;
            ensure!(!p.preserved, "retired versions are not new restore points");
            live.stage(Phase::Syncing);
            sync(vol)?;
            s.history = out.history;
            return self.commit(vol, s, p);
        };
        live.stage(Phase::Syncing);
        sync(vol)?;
        s.history.retain(|p| p.id != point.id);
        s.history.push(point.clone());
        self.commit(vol, s, point)
    }

    fn commit(&self, vol: &Volume, s: &mut Status, p: Point) -> Result<()> {
        vol.check()?;
        s.last_success = Some(p);
        s.pending = None;
        s.alert_days = 0;
        s.save(&self.path)
    }

    fn drill(&self, vol: &Volume, s: &mut Status) -> Result<()> {
        let id = s.last_success.as_ref().map(|p| p.id.clone());
        if let Some(k) = self.job.kopia() {
            fault("drill")?;
            k.drill(vol, id.as_deref().context("no recorded Kopia snapshot")?)?;
        } else {
            let out = worker::perform(
                self.cfg,
                vol,
                self.name,
                self.now,
                Action::Verify { id },
                None,
            )?;
            sync(vol)?;
            s.history = out.history;
            if s.last_success.is_none() && s.pending.is_none() {
                s.last_success = out.point;
            }
        }
        vol.check()?;
        s.last_drill = Some(live::now());
        s.save(&self.path)
    }

    pub fn execute(&self, mode: Mode) -> Result<Value> {
        if mode == Mode::Tick && self.job.schedule() == Schedule::Manual {
            return self.query();
        }
        let _lease = state::lock(&self.path)?;
        let result = self.execute_locked(mode);
        if result.is_err() {
            // The primary record itself may be unreadable. Keep alert throttling
            // independent so a corrupt record is never replaced with defaults.
            let notice = self.path.with_extension("failure");
            let notified = plugbak::read_json::<u64>(&notice).ok();
            if notified.is_none_or(|last| !state::same_day(last, self.now)) {
                notify(
                    self.cfg,
                    &format!("{}: job failed; check the journal", self.name),
                    true,
                );
                if let Err(error) = plugbak::write_json(&notice, &self.now) {
                    eprintln!("could not record failure notification: {error:#}");
                }
            }
        }
        result
    }

    fn execute_locked(&self, mode: Mode) -> Result<Value> {
        let mut s = Status::read(&self.path)?;
        let now = self.now;
        let physical = matches!(self.target, Target::Btrfs { .. });
        let automatic = mode == Mode::Tick;
        let schedule = self.job.schedule();
        if let Some(days) = s.overdue(schedule, now) {
            notify(
                self.cfg,
                &format!("{}: {days} days without a successful backup", self.name),
                days >= 14,
            );
            s.save(&self.path)?;
        }
        if let Some(p) = &s.last_success {
            ensure!(now >= p.created, "clock earlier than last backup");
        }
        let backup = mode == Mode::Run || (automatic && s.backup_due(schedule, now));
        let verify = mode == Mode::Verify || (automatic && state::due(s.last_drill, now));
        let scrub = automatic && physical && state::due(s.last_scrub, now);
        if !backup && !verify && !scrub {
            return self.query();
        }
        let mut live = Recorder::new(&self.path, now);
        let result = self.target.mounted(false, |vol| {
            s.since.get_or_insert(now);
            s.attempt = Attempt::Running;
            s.phase = Some(Phase::Checking);
            s.mount = if physical {
                Mount::InUse
            } else {
                Mount::Directory
            };
            s.updated_at = Some(now);
            live.stage(Phase::Checking);
            s.attempted_at = Some(now);
            s.save(&self.path)?;
            if physical {
                vol.health()?;
                s.last_health_check = Some(live::now());
            }
            if backup {
                self.backup(vol, &mut s, &mut live)?;
            }
            if verify {
                live.stage(Phase::Drill);
                self.drill(vol, &mut s)?;
            }
            if scrub {
                live.stage(Phase::Scrub);
                vol.scrub(&mut |frame| live.update(frame))?;
                vol.check()?;
                s.last_scrub = Some(live::now());
            }
            let capacity = space(vol.root(), 0)?;
            s.space_free = Some(capacity.available);
            s.space_total = Some(capacity.total);
            s.space_at = Some(live::now());
            live.stage(Phase::Releasing);
            vol.check()?;
            Ok(if vol.owns_mount() {
                Mount::Released
            } else if physical {
                Mount::Borrowed
            } else {
                Mount::Directory
            })
        });
        s.updated_at = Some(live::now());
        match result {
            Ok(Some(mount)) => {
                s.mount = mount;
                s.phase = None;
                s.attempt = Attempt::Complete;
                s.save(&self.path)?;
                if automatic && backup {
                    notify(
                        self.cfg,
                        &format!(
                            "{}: backup complete. Check mounts before unplugging.",
                            self.name
                        ),
                        false,
                    );
                }
            }
            Ok(None) => {
                if s.attempt != Attempt::Waiting {
                    s.attempt = Attempt::Waiting;
                    s.mount = Mount::Offline;
                    s.phase = None;
                    s.attempted_at = Some(now);
                    s.save(&self.path)?;
                }
                if !automatic {
                    bail!("target offline");
                }
            }
            Err(error) => {
                s.attempt = Attempt::Failed;
                s.phase = Some(live.phase);
                s.mount = Mount::Unknown;
                s.attempted_at = Some(now);
                if let Err(save_error) = s.save(&self.path) {
                    eprintln!("could not save job failure: {save_error:#}");
                }
                return Err(error);
            }
        }
        self.query()
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Mode {
    Run,
    Tick,
    Verify,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drill_completion_is_not_backdated_to_the_start_of_the_attempt() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        let target = root.path().join("target");
        let state = root.path().join("state");
        std::fs::create_dir_all(source.join("docs"))?;
        std::fs::create_dir(&target)?;
        std::fs::write(source.join("docs/note"), "recovery sample")?;
        let cfg = Config::parse(&format!(
            r#"
state_dir = {state:?}
[targets.data]
type = "directory"
path = {target:?}
id = "timing"
[jobs.notes]
engine = "archive"
target = "data"
source = {source:?}
rules = [{{path = "docs", mode = "archive"}}]
"#
        ))?;
        let started = live::now() - 120;
        enroll(&cfg, "data", started)?;
        let job = Task::new(&cfg, "notes", started)?;
        let before = live::now();
        let result = job.execute(Mode::Tick)?;
        assert_eq!(result["attempted_at"], started);
        let drill = result["last_drill"]
            .as_u64()
            .context("drill was not recorded")?;
        assert!((before..=live::now()).contains(&drill));
        assert!(result["last_scrub"].is_null());
        Ok(())
    }
}
