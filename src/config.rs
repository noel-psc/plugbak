use anyhow::{Context, Result, ensure};
use plugbak::{Rule, check_name, check_relative, disk::Target, kopia::Kopia, validate_rules};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub state_dir: PathBuf,
    pub archive_user: Option<String>,
    pub notify_user: Option<String>,
    pub targets: BTreeMap<String, Target>,
    pub jobs: BTreeMap<String, Job>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "engine", rename_all = "lowercase", deny_unknown_fields)]
pub enum Job {
    Archive {
        target: String,
        source: PathBuf,
        rules: Vec<Rule>,
    },
    Kopia {
        target: String,
        source: PathBuf,
        config: PathBuf,
        sample: PathBuf,
    },
}

impl Job {
    pub fn target(&self) -> &str {
        match self {
            Self::Archive { target, .. } | Self::Kopia { target, .. } => target,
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
        let cfg: Self = toml::from_str(
            &std::fs::read_to_string(path).with_context(|| format!("read config {path:?}"))?,
        )?;
        ensure!(
            cfg.state_dir.is_absolute() && !cfg.jobs.is_empty(),
            "expected absolute state_dir and at least one job"
        );
        let mut ids = BTreeSet::new();
        let mut paths = BTreeSet::new();
        for (key, t) in &cfg.targets {
            check_name(key)?;
            t.validate()?;
            ensure!(
                ids.insert(t.id()) && paths.insert(t.path()),
                "duplicate target; share one target between jobs instead"
            );
            ensure!(
                t.path().is_absolute() && !cfg.state_dir.starts_with(t.path()),
                "host state must be outside the target"
            );
        }
        for (name, job) in &cfg.jobs {
            check_name(name)?;
            ensure!(
                cfg.targets.contains_key(job.target()),
                "unknown target for {name}"
            );
            match job {
                Job::Archive { source, rules, .. } => {
                    ensure!(source.is_absolute(), "expected absolute archive source");
                    validate_rules(rules)?;
                    for rule in rules {
                        let scope = source.join(&rule.path);
                        ensure!(
                            !cfg.state_dir.starts_with(&scope),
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
        Ok(cfg)
    }

    pub fn job(&self, name: &str) -> Result<(&Job, &Target)> {
        let job = self.jobs.get(name).context("unknown job")?;
        Ok((job, &self.targets[job.target()]))
    }
}
