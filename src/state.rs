use crate::config::Schedule;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Local};
use plugbak::{check_name, progress::Phase, read_json, write_public_json};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Point {
    pub id: String,
    pub created: u64,
    pub preserved: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Attempt {
    #[default]
    Unknown,
    Waiting,
    Running,
    Failed,
    Complete,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum Mount {
    #[default]
    Unknown,
    Directory,
    InUse,
    Borrowed,
    Released,
    Offline,
}

/// All fields are safe for the read-only status view. Never retain file paths,
/// backup credentials or raw stderr in the public record.
#[derive(Debug, Serialize, Deserialize, Default)]
pub struct Status {
    pub since: Option<u64>,
    pub attempt: Attempt,
    pub attempted_at: Option<u64>,
    pub updated_at: Option<u64>,
    pub space_at: Option<u64>,
    pub phase: Option<Phase>,
    #[serde(default)]
    pub mount: Mount,
    pub pending: Option<String>,
    pub last_success: Option<Point>,
    pub last_drill: Option<u64>,
    pub last_scrub: Option<u64>,
    pub last_health_check: Option<u64>,
    pub space_free: Option<u64>,
    pub space_total: Option<u64>,
    pub history: Vec<Point>,
    pub alert_days: u64,
}

fn local_days(from: u64, to: u64) -> Option<i64> {
    let local = |t: u64| {
        DateTime::from_timestamp(t as i64, 0).map(|dt| dt.with_timezone(&Local).date_naive())
    };
    Some(local(to)?.signed_duration_since(local(from)?).num_days())
}

pub fn same_day(a: u64, b: u64) -> bool {
    local_days(a, b) == Some(0)
}

pub fn due(last: Option<u64>, now: u64) -> bool {
    last.is_none_or(|at| now.saturating_sub(at) >= 30 * 86400)
}

impl Status {
    pub fn read(path: &Path) -> Result<Self> {
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let state: Self = read_json(path)?;
        if let Some(id) = state.pending.as_ref() {
            check_name(id)?;
        }
        Ok(state)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        write_public_json(path, self)
    }

    pub fn backup_due(&self, schedule: Schedule, now: u64) -> bool {
        let interval = match schedule {
            Schedule::Daily => 1,
            Schedule::Weekly => 7,
            Schedule::Manual => return false,
        };
        self.pending.is_some()
            || self
                .last_success
                .as_ref()
                .and_then(|point| local_days(point.created, now))
                .is_none_or(|days| days >= interval)
    }

    pub fn overdue(&mut self, schedule: Schedule, now: u64) -> Option<u64> {
        let reminder = schedule.reminder_after_days()?;
        let start = self
            .last_success
            .as_ref()
            .map(|p| p.created)
            .or(self.since)?;
        let age = now.saturating_sub(start) / 86400;
        let next = if age >= 14 {
            14
        } else if age >= reminder {
            reminder
        } else {
            0
        };
        if next <= self.alert_days {
            return None;
        }
        self.alert_days = next;
        Some(age)
    }
}

pub fn path(dir: &Path, job: &str, id: &str) -> PathBuf {
    dir.join(format!("{job}.{id}.json"))
}

pub fn lock(path: &Path) -> Result<File> {
    let parent = path.parent().context("no state directory")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(parent)?;
    let md = fs::symlink_metadata(parent)?;
    ensure!(
        md.is_dir() && md.uid() == rustix::process::geteuid().as_raw() && md.mode() & 0o022 == 0,
        "state directory must belong to the caller and not be writable by others"
    );
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    lock.try_lock().context("job already running")?;
    Ok(lock)
}
