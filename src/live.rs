//! Transient, sanitized observations. They never commit or authorize a backup.
use anyhow::{Context, Result};
use plugbak::progress::{Phase, Progress};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Owner {
    pid: u32,
    boot: String,
    start_ticks: u64,
}

impl Owner {
    fn read(pid: u32) -> Option<Self> {
        // /proc/PID/stat field 2 is parenthesized and may contain spaces and ')'.
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
        if matches!(fields.next()?, "Z" | "X") {
            return None;
        }
        let start_ticks = fields.nth(18)?.parse().ok()?;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        Some(Self {
            pid,
            boot,
            start_ticks,
        })
    }
}

#[derive(Deserialize, Serialize)]
struct Observation {
    owner: Owner,
    started: u64,
    updated: u64,
    progress: Progress,
}

pub fn current(state: &Path, started: Option<u64>) -> Option<(Progress, u64)> {
    let obs: Observation = plugbak::read_json(&state.with_extension("live")).ok()?;
    if Some(obs.started) != started || Owner::read(obs.owner.pid)? != obs.owner {
        return None;
    }
    Some((obs.progress, obs.updated))
}

pub struct Recorder {
    path: PathBuf,
    observation: Option<Observation>,
    pub phase: Phase,
}
impl Recorder {
    pub fn new(state: &Path, started: u64) -> Self {
        let phase = Phase::Checking;
        let observation = Owner::read(std::process::id()).map(|owner| Observation {
            owner,
            started,
            updated: started,
            progress: Progress::stage(phase),
        });
        Self {
            path: state.with_extension("live"),
            observation,
            phase,
        }
    }
    pub fn stage(&mut self, phase: Phase) {
        self.update(Progress::stage(phase));
    }
    pub fn update(&mut self, progress: Progress) {
        self.phase = progress.phase;
        let Some(obs) = self.observation.as_mut() else {
            return;
        };
        obs.progress = progress;
        obs.updated = now();
        if let Err(error) = replace(&self.path, obs) {
            // A failed display channel must not stop a healthy backup.
            eprintln!("progress unavailable: {error:#}");
            self.observation = None;
            let _ = fs::remove_file(&self.path);
        }
    }
}
impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn replace(path: &Path, obs: &Observation) -> Result<()> {
    // Atomic visibility is sufficient for transient frames. Don't fsync each tick.
    let temp = tempfile::NamedTempFile::new_in(path.parent().context("missing state parent")?)?;
    serde_json::to_writer(temp.as_file(), obs)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    temp.persist(path)?;
    Ok(())
}
