use anyhow::{Context, Result, ensure};
use plugbak::{Rule, check_name, check_relative, disk::Target, kopia::Kopia, validate_rules};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub state_dir: PathBuf,
    pub archive_user: Option<String>,
    pub notify_user: Option<String>,
    pub targets: BTreeMap<String, Target>,
    pub jobs: BTreeMap<String, Job>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Schedule {
    #[default]
    Daily,
    Weekly,
    Manual,
}

impl Schedule {
    pub fn reminder_after_days(self) -> Option<u64> {
        match self {
            Self::Daily => Some(7),
            Self::Weekly => Some(8),
            Self::Manual => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "engine", rename_all = "lowercase", deny_unknown_fields)]
pub enum Job {
    Archive {
        target: String,
        source: PathBuf,
        rules: Vec<Rule>,
        #[serde(default)]
        schedule: Schedule,
    },
    Kopia {
        target: String,
        source: PathBuf,
        config: PathBuf,
        sample: PathBuf,
        #[serde(default)]
        schedule: Schedule,
    },
}

impl Job {
    pub fn target(&self) -> &str {
        match self {
            Self::Archive { target, .. } | Self::Kopia { target, .. } => target,
        }
    }

    pub fn schedule(&self) -> Schedule {
        match self {
            Self::Archive { schedule, .. } | Self::Kopia { schedule, .. } => *schedule,
        }
    }

    pub fn kopia(&self) -> Option<Kopia> {
        match self {
            Self::Kopia {
                source,
                config,
                sample,
                ..
            } => Some(Kopia {
                config: config.clone(),
                source: source.clone(),
                sample: sample.clone(),
            }),
            Self::Archive { .. } => None,
        }
    }
}

impl Config {
    /// Parsing must not touch source or target disks: status also works while offline.
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read config {path:?}"))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.state_dir.is_absolute() && !self.jobs.is_empty(),
            "expected absolute state_dir and at least one job"
        );
        let mut ids = BTreeSet::new();
        let mut paths = BTreeSet::new();
        for (key, t) in &self.targets {
            check_name(key)?;
            t.validate()?;
            ensure!(
                ids.insert(t.id()) && paths.insert(t.path()),
                "duplicate target; share one target between jobs instead"
            );
            ensure!(
                t.path().is_absolute() && !self.state_dir.starts_with(t.path()),
                "host state must be outside the target"
            );
        }
        for (name, job) in &self.jobs {
            check_name(name)?;
            ensure!(
                self.targets.contains_key(job.target()),
                "unknown target for {name}"
            );
            match job {
                Job::Archive { source, rules, .. } => {
                    ensure!(source.is_absolute(), "expected absolute archive source");
                    validate_rules(rules)?;
                    for rule in rules {
                        let scope = source.join(&rule.path);
                        ensure!(
                            !self.state_dir.starts_with(&scope),
                            "host state inside archive source"
                        );
                    }
                }
                Job::Kopia {
                    source,
                    config,
                    sample,
                    ..
                } => {
                    ensure!(
                        source.is_absolute() && config.is_absolute(),
                        "expected absolute Kopia paths"
                    );
                    check_relative(sample)?;
                }
            }
        }
        Ok(())
    }

    pub fn job(&self, name: &str) -> Result<(&Job, &Target)> {
        let job = self.jobs.get(name).context("unknown job")?;
        Ok((job, &self.targets[job.target()]))
    }
}
