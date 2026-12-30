//! Operations performed as the archive owner, never as the privileged disk manager.
use crate::{
    Entries, Kind, Manifest, Rule, Snapshot, all_snapshots, catalog, check_name,
    disk::Target,
    fault, hash, load_snapshot, mkdir,
    progress::{Phase, Progress},
    publish, read_json, retention, same_mount, seal, storage, sync_dir, write_json,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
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
    let available = bytes(st.f_bavail)?;
    #[cfg(feature = "fault-injection")]
    if let Ok(sample) = std::env::var("PLUGBAK_TEST_SPACE") {
        let (total, free) = sample
            .split_once(',')
            .context("expected total,free in bytes")?;
        return Space::from_bytes(total.parse()?, available.min(free.parse()?), required);
    }
    Space::from_bytes(bytes(st.f_blocks)?, available, required)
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
    inode: Option<u64>,
}

pub fn new_run_id() -> Result<String> {
    let mut random = [0; 16];
    openssl::rand::rand_bytes(&mut random)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    Ok(format!("r{stamp:020}-{}", &hash(&random)[..24]))
}

fn quarantined(base: &Path) -> Result<bool> {
    let area = base.join("quarantine");
    if let Err(e) = area.symlink_metadata() {
        if e.kind() == std::io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(e.into());
    }
    directory(base, &area)?;
    for entry in fs::read_dir(area)? {
        let path = entry?.path();
        directory(base, &path)?;
        if fs::read_dir(path)?.next().transpose()?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub struct Store<'a> {
    pub target: &'a Target,
    pub root: &'a Path,
    pub job: &'a str,
    pub source: &'a Path,
    pub rules: &'a [Rule],
}

impl Store<'_> {
    pub(crate) fn checked_base(&self) -> Result<PathBuf> {
        check_name(self.job)?;
        self.target.check_root(self.root)?;
        let base = self.root.join("PlugBak");
        check_repository(self.root, &base, self.target)?;
        Ok(base)
    }

    fn source_entries(
        &self,
        base: &Path,
        register: bool,
        report: Option<&mut dyn FnMut(Progress)>,
    ) -> Result<Entries> {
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
        let entries = storage::scan_with_progress(self.source, self.rules, report)?;
        if new {
            write_json(&record, &binding)?;
        }
        Ok(entries)
    }

    /// A target-side intent survives loss of the host index. An acknowledged intent
    /// may be replaced; an unacknowledged publication must be verified, not copied again.
    pub fn run(
        &self,
        requested: &str,
        acknowledged: Option<&str>,
        now: u64,
        report: &mut dyn FnMut(Progress),
    ) -> Result<String> {
        report(Progress::stage(Phase::Checking));
        check_name(requested)?;
        let base = self.checked_base()?;
        if let Some(owner) = retention::pending_job(&base)? {
            ensure!(
                owner == self.job,
                "unfinished retirement: run {owner} first"
            );
        }
        let entries = self.source_entries(&base, true, Some(report))?;
        report(Progress::stage(Phase::Retaining));
        retention::recover(&base, self.job)?;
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
                    if let Err(error) =
                        self.verify_point_with_progress(&intent.id, false, Some(report))
                    {
                        // Do not move arbitrary historical directories or interpret a
                        // transient read/lease failure as evidence of damaged data.
                        let io_failure = error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                            !matches!(
                                e.kind(),
                                std::io::ErrorKind::NotFound
                                    | std::io::ErrorKind::InvalidData
                                    | std::io::ErrorKind::UnexpectedEof
                            )
                        });
                        let lookup_failure = error
                            .downcast_ref::<rustix::io::Errno>()
                            .is_some_and(|e| *e != rustix::io::Errno::NOENT);
                        if intent.id != requested || io_failure || lookup_failure {
                            return Err(error);
                        }
                        self.checked_base()?;
                        directory(&base, &prior)?;
                        ensure!(
                            intent.inode == Some(prior.symlink_metadata()?.ino()),
                            "unrecognized publication; refusing quarantine"
                        );
                        let quarantine = base.join("quarantine").join(self.job);
                        mkdir(&base, &quarantine)?;
                        publish(&prior, &quarantine.join(&intent.id))?;
                        return Err(
                            error.context(format!("quarantined damaged publication {}", intent.id))
                        );
                    }
                    sync_dir(&published)?;
                    return Ok(intent.id);
                }
                if base
                    .join("quarantine")
                    .join(self.job)
                    .join(&intent.id)
                    .try_exists()?
                {
                    if requested == intent.id {
                        id = new_run_id()?;
                    }
                } else {
                    id = intent.id;
                }
            }
        }
        ensure!(
            !published.join(&id).try_exists()?,
            "refusing to replace an existing point"
        );
        self.checked_base()?;
        let stage = work.join(&id);
        if stage.try_exists()? {
            // Only the named temporary directory of this unfinished transfer is disposable.
            let unfinished: Intent = read_json(&intent_path)?;
            ensure!(
                unfinished.id == id && Some(id.as_str()) != acknowledged,
                "foreign staging directory"
            );
            directory(&base, &stage)?;
            ensure!(
                unfinished.inode == Some(stage.symlink_metadata()?.ino()),
                "unrecognized staging directory"
            );
            remove_staging(&base, &stage)?;
        }
        write_json(
            &intent_path,
            &Intent {
                id: id.clone(),
                inode: None,
            },
        )?;
        if space(&base, 0)?.needs_cleanup() && !quarantined(&base)? {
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
        // Prepare in a private, unique directory. Only after durable binding
        // may retries treat a particular staging inode as disposable.
        let temp = tempfile::Builder::new().prefix("init-").tempdir_in(&work)?;
        write_json(
            &intent_path,
            &Intent {
                id: id.clone(),
                inode: Some(temp.path().symlink_metadata()?.ino()),
            },
        )?;
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            temp.path(),
            rustix::fs::CWD,
            &stage,
            rustix::fs::RenameFlags::NOREPLACE,
        )?;
        let _ = temp.keep(); // The inode now lives at `stage`, not the temporary path.
        sync_dir(&work)?;
        let data = stage.join("data");
        fs::create_dir(&data)?;
        storage::transfer_with_progress(self.source, &data, &entries, &history, Some(report))?;
        fault("transfer")?;
        ensure!(
            self.source_entries(&base, false, Some(report))? == entries,
            "source changed during backup"
        );
        report(Progress::stage(Phase::Publishing));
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
        // An unrelated broken seal blocks retirement, not recovery of a known ID.
        let base = self.checked_base()?;
        let mut selected = None;
        for (folder, preserved) in [("snapshots", false), ("preserved", true)] {
            let path = base.join(folder).join(self.job).join(id);
            if !path.try_exists()? {
                continue;
            }
            ensure!(
                selected.is_none(),
                "ambiguous recovery point; finish retirement first"
            );
            let snapshot = load_snapshot(&base, &path, preserved)?;
            ensure!(
                snapshot.manifest.id == id && snapshot.manifest.job == self.job,
                "misplaced restore point"
            );
            selected = Some(snapshot);
        }
        selected.context("unknown restore point")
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
        self.verify_point_with_progress(id, drill, None)
    }

    fn verify_point_with_progress(
        &self,
        id: &str,
        drill: bool,
        report: Option<&mut dyn FnMut(Progress)>,
    ) -> Result<()> {
        let point = self.point(id)?;
        let data = point.path.join("data");
        let entries = &point.manifest.entries;
        storage::verify_with_progress(&data, entries, report)?;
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

    pub fn clean(
        &self,
        confirmation: Option<&str>,
        now: u64,
        acknowledged: Option<&str>,
    ) -> Result<serde_json::Value> {
        let base = self.checked_base()?;
        ensure!(
            !quarantined(&base)?,
            "quarantined versions need review before retirement"
        );
        let entries = self.source_entries(&base, false, None)?;
        let intent_path = base.join("work").join(self.job).join("intent.json");
        let mut blocked = false;
        if intent_path.try_exists()? {
            same_mount(&base, &intent_path)?;
            let intent: Intent = read_json(&intent_path)?;
            check_name(&intent.id)?;
            blocked = acknowledged != Some(&intent.id)
                && base
                    .join("snapshots")
                    .join(self.job)
                    .join(&intent.id)
                    .try_exists()?;
        }
        let plan = retention::preview(&base, self.job, now)?;
        let token = hash(&serde_json::to_vec(&(
            self.target.id(),
            self.job,
            self.rules,
            &entries,
            &plan.token,
        ))?);
        let mut report = serde_json::to_value(&plan)?;
        if blocked {
            ensure!(
                confirmation.is_none(),
                "retry the published backup before cleanup"
            );
            report["token"] = serde_json::Value::Null;
            report["blocked"] = "verify the published backup with run before cleanup".into();
            return Ok(report);
        }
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
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let mode = dir.metadata()?.mode();
    if mode & 0o200 == 0 {
        dir.set_permissions(fs::Permissions::from_mode((mode & 0o7777) | 0o200))?;
    }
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
