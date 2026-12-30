//! Operations performed as the archive owner, never as the privileged disk manager.
use crate::{
    Entries, Kind, Manifest, Rule, Snapshot, all_snapshots, catalog, check_name, disk::Target,
    fault, hash, mkdir, publish, read_json, retention, same_mount, seal, storage, sync_dir,
    write_json,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct Space {
    pub total: u64,
    pub available: u64,
    pub free_percent: u64,
    projected: u64,
}

impl Space {
    pub fn from_bytes(total: u64, free: u64, required: u64) -> Result<Self> {
        ensure!(total > 0 && free <= total, "invalid filesystem capacity");
        let pct = |n: u64| (u128::from(n) * 100 / u128::from(total)) as u64;
        Ok(Self {
            total,
            available: free,
            free_percent: pct(free),
            projected: pct(free.saturating_sub(required)),
        })
    }
    pub fn needs_cleanup(&self) -> bool {
        self.free_percent < 10
    }
    pub fn can_write(&self) -> bool {
        self.projected >= 5
    }
}

pub fn space(base: &Path, required: u64) -> Result<Space> {
    let st = rustix::fs::statvfs(base)?;
    let bytes = |blocks: u64| {
        blocks
            .checked_mul(st.f_frsize)
            .context("filesystem capacity overflow")
    };
    Space::from_bytes(bytes(st.f_blocks)?, bytes(st.f_bavail)?, required)
}

fn directory(root: &Path, path: &Path) -> Result<()> {
    same_mount(root, path)?;
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "not a directory: {path:?}"
    );
    Ok(())
}

const FORMAT: &str = "plugbak-archive-v1";

fn check_repository(root: &Path, base: &Path, target: &Target) -> Result<()> {
    directory(root, base)?;
    let marker = base.join("repository.json");
    same_mount(root, &marker)?;
    let (format, id): (String, String) = read_json(&marker)?;
    ensure!(
        format == FORMAT && id == target.id(),
        "unknown or mismatched archive format"
    );
    Ok(())
}

pub fn enroll(root: &Path, target: &Target) -> Result<()> {
    target.check_root(root)?;
    let base = root.join("PlugBak");
    if !base.try_exists()? {
        mkdir(root, &base)?;
    }
    directory(root, &base)?;
    if fs::read_dir(&base)?.next().transpose()?.is_none() {
        write_json(&base.join("repository.json"), &(FORMAT, target.id()))?;
    }
    check_repository(root, &base, target)
}

#[derive(Serialize, Deserialize)]
struct Intent {
    id: String,
    rules: Vec<Rule>,
}

pub struct Store<'a> {
    pub target: &'a Target,
    pub root: &'a Path,
    pub job: &'a str,
    pub source: &'a Path,
    pub rules: &'a [Rule],
}

impl Store<'_> {
    fn checked_base(&self) -> Result<PathBuf> {
        check_name(self.job)?;
        self.target.check_root(self.root)?;
        let base = self.root.join("PlugBak");
        check_repository(self.root, &base, self.target)?;
        Ok(base)
    }

    fn source_entries(&self, base: &Path, register: bool) -> Result<Entries> {
        use std::os::unix::fs::MetadataExt;
        crate::validate_rules(self.rules)?;
        ensure!(
            self.source.is_absolute() && self.source.canonicalize()? == self.source,
            "source must be a real absolute directory"
        );
        let physical = base.canonicalize()?;
        ensure!(!self.source.starts_with(&physical), "source inside archive");
        for rule in self.rules {
            ensure!(
                !physical.starts_with(self.source.join(&rule.path)),
                "archive inside source"
            );
        }
        let meta = self.source.metadata()?;
        let fsid = rustix::fs::statvfs(self.source)?.f_fsid;
        let binding = hash(&serde_json::to_vec(&(self.source, fsid, meta.ino()))?);
        let state = base.join("sources");
        if register {
            mkdir(base, &state)?;
        }
        directory(base, &state)?;
        let record = state.join(self.job);
        let new = register && !record.try_exists()?;
        if new {
            ensure!(
                catalog(base, self.job)?.is_empty(),
                "cannot rebind existing history to an unknown source"
            );
        } else {
            same_mount(base, &record)?;
            ensure!(
                read_json::<String>(&record)? == binding,
                "source identity changed"
            );
        }
        let entries = storage::scan(self.source, self.rules)?;
        if new {
            write_json(&record, &binding)?;
        }
        Ok(entries)
    }

    /// A target-side intent survives loss of the host index. An acknowledged intent
    /// may be replaced; an unacknowledged publication must be verified, not copied again.
    pub fn run(&self, requested: &str, acknowledged: Option<&str>, now: u64) -> Result<String> {
        check_name(requested)?;
        let base = self.checked_base()?;
        let entries = self.source_entries(&base, true)?;
        let work = base.join("work").join(self.job);
        let published = base.join("snapshots").join(self.job);
        mkdir(&base, &work)?;
        mkdir(&base, &published)?;
        let intent_path = work.join("intent.json");
        let mut id = requested.to_owned();
        if intent_path.try_exists()? {
            same_mount(&base, &intent_path)?;
            let intent: Intent = read_json(&intent_path)?;
            check_name(&intent.id)?;
            if acknowledged != Some(&intent.id) {
                let prior = published.join(&intent.id);
                if prior.try_exists()? {
                    self.verify_point(&intent.id, false)?;
                    sync_dir(&published)?;
                    return Ok(intent.id);
                }
                ensure!(
                    intent.rules == self.rules,
                    "previous transaction has different rules"
                );
                id = intent.id;
            }
        }
        ensure!(
            !published.join(&id).try_exists()?,
            "refusing to replace an existing point"
        );
        self.checked_base()?;
        retention::recover(&base, self.job)?;
        let stage = work.join(&id);
        if stage.try_exists()? {
            // Only the named temporary directory of this unfinished transfer is disposable.
            let unfinished: Intent = read_json(&intent_path)?;
            ensure!(
                unfinished.id == id && Some(id.as_str()) != acknowledged,
                "foreign staging directory"
            );
            directory(&base, &stage)?;
            remove_staging(&base, &stage)?;
        }
        write_json(
            &intent_path,
            &Intent {
                id: id.clone(),
                rules: self.rules.to_vec(),
            },
        )?;
        if space(&base, 0)?.needs_cleanup() {
            self.checked_base()?;
            retention::automatic(&base, self.job, now)?;
        }
        let history = all_snapshots(&base)?;
        // Transfer reserves non-shared payload only after attempting verified clones.
        let required = (entries.len() as u64 + 1).saturating_mul(4096);
        ensure!(
            space(&base, required)?.can_write(),
            "insufficient space for {required} estimated bytes plus 5% reserve"
        );
        self.checked_base()?;
        fs::create_dir(&stage)?;
        let data = stage.join("data");
        fs::create_dir(&data)?;
        storage::transfer(self.source, &data, &entries, &history)?;
        fault("transfer")?;
        ensure!(
            self.source_entries(&base, false)? == entries,
            "source changed during backup"
        );
        let manifest = Manifest {
            job: self.job.to_owned(),
            id: id.clone(),
            created: now,
            entries,
            rules: self.rules.to_owned(),
        };
        seal(&stage, &manifest)?;
        fault("sealed")?;
        self.checked_base()?;
        ensure!(
            space(&base, 0)?.can_write(),
            "below 5% reserve after transfer"
        );
        publish(&stage, &published.join(&id))?;
        fault("published")?;
        Ok(id)
    }

    pub fn points(&self) -> Result<Vec<Snapshot>> {
        catalog(&self.checked_base()?, self.job)
    }

    fn point(&self, id: &str) -> Result<Snapshot> {
        check_name(id)?;
        let mut points = self.points()?.into_iter().filter(|p| p.manifest.id == id);
        let point = points.next().context("unknown restore point")?;
        ensure!(
            points.next().is_none(),
            "retirement in progress; finish recovery before restoring"
        );
        Ok(point)
    }

    pub fn restore(&self, id: &str, relative: &Path, destination: &Path) -> Result<()> {
        crate::check_relative(relative)?;
        let point = self.point(id)?;
        let output = destination
            .parent()
            .context("no output parent")?
            .canonicalize()?;
        ensure!(
            !output.starts_with(self.root.canonicalize()?),
            "restore outside the backup target"
        );
        storage::restore(
            &point.path.join("data"),
            &point.manifest.entries,
            relative,
            destination,
        )
    }

    pub fn verify_point(&self, id: &str, drill: bool) -> Result<()> {
        let point = self.point(id)?;
        let data = point.path.join("data");
        let entries = &point.manifest.entries;
        storage::verify(&data, entries)?;
        if drill {
            let (relative, entry) = entries
                .iter()
                .filter(|(_, e)| e.kind == Kind::File)
                .min_by_key(|(_, e)| e.size)
                .context("no regular file available for a restore drill")?;
            let tmp = tempfile::tempdir()?;
            let restored = tmp.path().join("sample");
            storage::restore(&data, entries, relative, &restored)?;
            ensure!(
                crate::digest(&restored)? == entry.digest,
                "restored bytes differ"
            );
        }
        Ok(())
    }

    pub fn clean(&self, confirmation: Option<&str>, now: u64) -> Result<serde_json::Value> {
        let base = self.checked_base()?;
        let entries = self.source_entries(&base, false)?;
        let plan = retention::preview(&base, self.job, now)?;
        let token = hash(&serde_json::to_vec(&(
            self.target.id(),
            self.job,
            self.rules,
            &entries,
            &plan.token,
        ))?);
        let mut report = serde_json::to_value(&plan)?;
        report["token"] = token.clone().into();
        if let Some(confirm) = confirmation {
            ensure!(
                confirm == token,
                "not confirmed or stale plan; preview again"
            );
            self.checked_base()?;
            retention::apply(&base, self.job, now, &plan.token)?;
        }
        Ok(report)
    }
}

fn remove_staging(base: &Path, path: &Path) -> Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let next = entry.path();
        same_mount(base, &next)?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            remove_staging(base, &next)?;
        } else if kind.is_file() || kind.is_symlink() {
            fs::remove_file(next)?;
        } else {
            bail!("unexpected object under staging directory");
        }
    }
    fs::remove_dir(path)?;
    Ok(())
}
