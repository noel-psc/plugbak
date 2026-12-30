use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    Entry, Kind, Manifest, Policy, Snapshot, all_snapshots, check_name, check_relative, digest,
    fault, hash, load_snapshot, mkdir, publish, read_json, rule_for, same_mount, seal, storage,
    sync_dir, write_json,
};

#[derive(Debug, Serialize)]
pub struct Plan {
    pub token: String,
    pub versions: Vec<Version>,
    pub ambiguous: BTreeMap<String, Vec<PathBuf>>,
    // Logical file sizes cannot predict free blocks on a reflink/compressed volume.
    pub estimated_reclaimable_bytes: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Version {
    pub id: String,
    pub created: u64,
    pub expired_bytes: u64,
    pub entries: BTreeMap<PathBuf, Protection>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protection {
    Archive,
    Until(u64),
    BeforeDeletion(String),
    Ambiguous,
    Parent,
    Expired { remaining_references: usize },
}

fn fingerprint(value: &impl Serialize) -> Result<String> {
    Ok(hash(&serde_json::to_vec(value)?))
}

// Never include process-local paths (notably /proc/self/fd/N) in approvals.
fn inventory<'a>(points: impl Iterator<Item = &'a Snapshot>) -> Result<String> {
    let mut records = Vec::new();
    for point in points {
        records.push((
            point.preserved,
            fs::symlink_metadata(&point.path)?.ino(),
            fingerprint(&point.manifest)?,
        ));
    }
    fingerprint(&records)
}

impl Protection {
    fn expired(&self) -> bool {
        matches!(self, Self::Expired { .. })
    }
}

fn protection(
    path: &Path,
    entry: &Entry,
    created: u64,
    later: &[&Snapshot],
    now: u64,
) -> Protection {
    let expired = Protection::Expired {
        remaining_references: 0,
    };
    let days = match entry.policy {
        Policy::Archive => return Protection::Archive,
        // Structural directories survive exactly when a descendant needs them.
        Policy::Exclude => return expired,
        Policy::Snapshot { days } | Policy::Preserve { days } => days,
    };
    let Some(next) = later
        .iter()
        .map(|p| &p.manifest)
        .find(|m| !matches!(rule_for(&m.rules, path), None | Some(Policy::Exclude)))
    else {
        return Protection::Ambiguous;
    };
    if matches!(entry.policy, Policy::Preserve { .. }) && !next.entries.contains_key(path) {
        return Protection::BeforeDeletion(next.id.clone());
    }
    match created.checked_add(u64::from(days) * 86_400) {
        Some(until) if now >= until => expired,
        until => Protection::Until(until.unwrap_or(u64::MAX)),
    }
}

fn select(base: &Path, job: &str, now: u64, points: &[Snapshot]) -> Result<Plan> {
    let active: Vec<_> = points
        .iter()
        .filter(|p| p.manifest.job == job && !p.preserved)
        .collect();
    let mut retiring = BTreeSet::new();
    let mut selected = Vec::new();
    let mut ambiguous = BTreeMap::new();
    // Only complete captures are evidence of absence. Walk backwards so that
    // removing the last witness of a deletion also freezes its predecessor.
    for index in (0..active.len().saturating_sub(1)).rev() {
        let manifest = &active[index].manifest;
        let mut entries = BTreeMap::new();
        let mut parents = BTreeSet::new();
        let mut expired_bytes = 0_u64;
        let mut retire = false;
        for (path, entry) in manifest.entries.iter().rev() {
            let mut reason = protection(path, entry, manifest.created, &active[index + 1..], now);
            if reason.expired() && parents.contains(path.as_path()) {
                reason = Protection::Parent;
            }
            if reason.expired() {
                retire = true;
                expired_bytes = expired_bytes
                    .checked_add(entry.size)
                    .ok_or_else(|| anyhow::anyhow!("logical size overflow"))?;
            } else {
                if let Protection::BeforeDeletion(id) = &reason {
                    retire |= retiring.contains(id.as_str());
                }
                if let Some(parent) = path.parent() {
                    parents.insert(parent);
                }
            }
            entries.insert(path.clone(), reason);
        }
        if retire {
            retiring.insert(manifest.id.as_str());
            selected.push((
                manifest,
                Version {
                    id: manifest.id.clone(),
                    created: manifest.created,
                    expired_bytes,
                    entries,
                },
            ));
        } else {
            let unknown: Vec<_> = entries
                .into_iter()
                .filter_map(|(path, reason)| {
                    matches!(reason, Protection::Ambiguous).then_some(path)
                })
                .collect();
            if !unknown.is_empty() {
                ambiguous.insert(manifest.id.clone(), unknown);
            }
        }
    }

    // Count surviving versions, including other jobs and earlier preservations.
    let mut refs = HashMap::new();
    for (m, version) in &selected {
        for (path, reason) in &version.entries {
            let digest = &m.entries[path].digest;
            if reason.expired() && !digest.is_empty() {
                refs.insert(digest, 0_usize);
            }
        }
    }
    if !refs.is_empty() {
        for point in points {
            for entry in point.manifest.entries.values() {
                if let Some(count) = refs.get_mut(&entry.digest) {
                    *count += 1;
                }
            }
        }
        for (m, version) in &selected {
            for (path, reason) in &version.entries {
                if reason.expired()
                    && let Some(count) = refs.get_mut(&m.entries[path].digest)
                {
                    *count -= 1;
                }
            }
        }
        for (m, version) in &mut selected {
            for (path, reason) in &mut version.entries {
                if let Protection::Expired {
                    remaining_references,
                } = reason
                {
                    *remaining_references = refs
                        .get(&m.entries[path].digest)
                        .copied()
                        .unwrap_or_default();
                }
            }
        }
    }
    let versions: Vec<_> = selected
        .into_iter()
        .rev()
        .map(|(_, version)| version)
        .collect();
    let mut plan = Plan {
        token: String::new(),
        estimated_reclaimable_bytes: versions.is_empty().then_some(0),
        versions,
        ambiguous,
    };
    let root = fs::metadata(base)?;
    plan.token = fingerprint(&(
        job,
        rustix::fs::statvfs(base)?.f_fsid,
        root.ino(),
        inventory(points.iter())?,
        &plan,
    ))?;
    Ok(plan)
}

fn ensure_idle(base: &Path, job: &str) -> Result<()> {
    check_name(job)?;
    if let Some(owner) = pending_job(base)? {
        anyhow::bail!("recover the interrupted retirement for job {owner} first");
    }
    Ok(())
}

fn planning_input(base: &Path) -> Result<Vec<Snapshot>> {
    let points = all_snapshots(base)?;
    let mut seen = BTreeSet::new();
    for p in &points {
        ensure!(
            seen.insert((&p.manifest.job, &p.manifest.id)),
            "conflicting preserved snapshot {}",
            p.manifest.id
        );
    }
    Ok(points)
}

pub fn preview(base: &Path, job: &str, now: u64) -> Result<Plan> {
    ensure_idle(base, job)?;
    select(base, job, now, &planning_input(base)?)
}

pub fn apply(base: &Path, job: &str, now: u64, token: &str) -> Result<()> {
    ensure_idle(base, job)?;
    ensure!(!token.trim().is_empty(), "cleanup needs a preview token");
    let points = planning_input(base)?;
    let plan = select(base, job, now, &points)?;
    ensure!(token == plan.token, "cleanup plan changed; preview again");
    if plan.versions.is_empty() {
        return Ok(());
    }
    for point in &points {
        verify(base, point)?;
    }
    execute(base, job, &points, &plan.versions, token)
}

/// Under the same exclusive lease, retire at most the original eligible set.
/// Re-measure actual capacity after each point, even when all its extents are shared.
pub fn automatic(base: &Path, job: &str, now: u64) -> Result<()> {
    ensure_idle(base, job)?;
    if !crate::archive::space(base, 0)?.needs_cleanup() {
        return Ok(());
    }
    let mut points = planning_input(base)?;
    let plan = select(base, job, now, &points)?;
    if plan.versions.is_empty() {
        return Ok(());
    }
    for point in &points {
        verify(base, point)?;
    }
    for (i, version) in plan.versions.iter().enumerate() {
        execute(
            base,
            job,
            &points,
            std::slice::from_ref(version),
            &plan.token,
        )?;
        if crate::archive::space(base, 0)?.free_percent >= 15 || i + 1 == plan.versions.len() {
            break;
        }
        // Subsequent journals must reflect the copies just verified and published.
        let index = points
            .iter()
            .position(|p| p.manifest.job == job && p.manifest.id == version.id)
            .context("retired snapshot missing from plan")?;
        if version.entries.values().all(Protection::expired) {
            points.remove(index);
        } else {
            let dest = base.join("preserved").join(job).join(&version.id);
            points[index] = load_snapshot(base, &dest, true)?;
        }
    }
    Ok(())
}

const PENDING: &str = "pending.json";
const PURGING: &str = "purging.json";

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

fn directory(base: &Path, path: &Path) -> Result<Option<u64>> {
    let Some(m) = metadata(path)? else {
        return Ok(None);
    };
    same_mount(base, path)?;
    ensure!(m.is_dir(), "expected directory {}", path.display());
    Ok(Some(m.ino()))
}

/// A retirement binds the inventory of every job. Under the target lease,
/// only its owner may resume it before another writer changes that inventory.
pub fn pending_job(base: &Path) -> Result<Option<String>> {
    Ok(pending_transaction(base)?.map(|(txn, _)| txn.job))
}

fn pending_transaction(base: &Path) -> Result<Option<(Transaction, bool)>> {
    let parent = base.join("retention");
    let mut found = None;
    for job in crate::children(base, &parent)? {
        let root = parent.join(&job);
        same_mount(base, &root)?;
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let path = entry.path();
            same_mount(base, &path)?;
            let name = entry.file_name();
            let name = name.to_str().context("invalid retirement entry")?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                // Interrupted preparation may leave an unpublished workspace.
                check_workspace(name)?;
                continue;
            }
            ensure!(
                kind.is_file() && matches!(name, PENDING | PURGING),
                "unexpected retirement entry {path:?}"
            );
            ensure!(
                found.is_none(),
                "conflicting retirement journals at {path:?}"
            );
            let txn = read_transaction(base, &job, &path)
                .with_context(|| format!("invalid retirement journal for job {job}"))?;
            found = Some((txn, name == PURGING));
        }
    }
    Ok(found)
}

fn check_envelope(base: &Path, path: &Path) -> Result<()> {
    for child in fs::read_dir(path)? {
        let child = child?;
        ensure!(
            matches!(
                child.file_name().to_str(),
                Some("data" | "manifest.json" | "seal")
            ),
            "unknown entry in {}",
            path.display()
        );
        same_mount(base, &child.path())?;
    }
    Ok(())
}

fn verify(base: &Path, point: &Snapshot) -> Result<()> {
    check_envelope(base, &point.path)?;
    storage::verify(&point.path.join("data"), &point.manifest.entries)
        .with_context(|| format!("cannot verify {}/{}", point.manifest.job, point.manifest.id))
}

// This record lives outside both catalogs. After a crash, neither a directory
// name nor a matching checksum alone authorizes reusing a published object.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Transaction {
    job: String,
    token: String,
    repository: u64,
    work: String,
    work_inode: u64,
    unchanged: String,
    retiring: BTreeMap<String, Retirement>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Retirement {
    original: Manifest,
    inode: u64,
    seal_digest: String,
    keep: BTreeSet<PathBuf>,
    preserved_inode: Option<u64>,
}

impl Retirement {
    fn subset(&self) -> Manifest {
        Manifest {
            job: self.original.job.clone(),
            id: self.original.id.clone(),
            created: self.original.created,
            rules: self.original.rules.clone(),
            entries: self
                .original
                .entries
                .iter()
                .filter(|(path, _)| self.keep.contains(*path))
                .map(|(path, entry)| (path.clone(), entry.clone()))
                .collect(),
        }
    }
}

impl Transaction {
    fn unchanged<'a>(&self, points: &'a [Snapshot]) -> impl Iterator<Item = &'a Snapshot> {
        points
            .iter()
            .filter(|p| p.manifest.job != self.job || !self.retiring.contains_key(&p.manifest.id))
    }
}

fn execute(
    base: &Path,
    job: &str,
    points: &[Snapshot],
    versions: &[Version],
    token: &str,
) -> Result<()> {
    let root = base.join("retention").join(job);
    mkdir(base, &root)?;
    let temp = tempfile::TempDir::with_prefix_in("txn-", &root)?;
    let work = temp.path();
    let mut txn = Transaction {
        job: job.into(),
        token: token.into(),
        repository: fs::metadata(base)?.ino(),
        work: work.file_name().unwrap().to_str().unwrap().into(),
        work_inode: fs::metadata(work)?.ino(),
        unchanged: String::new(),
        retiring: BTreeMap::new(),
    };
    let mut active = points
        .iter()
        .filter(|p| p.manifest.job == job && !p.preserved);
    for version in versions {
        let point = active
            .find(|p| p.manifest.id == version.id)
            .context("retirement source missing")?;
        let mut item = Retirement {
            original: point.manifest.clone(),
            inode: fs::symlink_metadata(&point.path)?.ino(),
            seal_digest: digest(&point.path.join("seal"))?,
            keep: version
                .entries
                .iter()
                .filter(|(_, p)| !p.expired())
                .map(|(path, _)| path.clone())
                .collect(),
            preserved_inode: None,
        };
        if !item.keep.is_empty() {
            let stage = work.join(format!("keep-{}", version.id));
            let data = stage.join("data");
            mkdir(base, &data)?;
            let subset = item.subset();
            storage::transfer(
                &point.path.join("data"),
                &data,
                &subset.entries,
                std::slice::from_ref(point),
            )?;
            seal(&stage, &subset)?;
            item.preserved_inode = directory(base, &stage)?;
            ensure!(
                item.preserved_inode.is_some(),
                "preserved staging directory disappeared"
            );
        }
        txn.retiring.insert(version.id.clone(), item);
    }
    txn.unchanged = inventory(txn.unchanged(points))?;
    // Publish the authorization only after every protected copy is durable.
    // Interrupted preparation leaves no authority to touch the originals.
    write_json(&work.join(PENDING), &(fingerprint(&txn)?, &txn))?;
    sync_dir(work)?;
    sync_dir(&root)?;
    let work = temp.keep();
    publish(&work.join(PENDING), &root.join(PENDING))?;
    finish(base, &txn, false)
}

fn finish(base: &Path, txn: &Transaction, purging: bool) -> Result<()> {
    let root = base.join("retention").join(&txn.job);
    let work = root.join(&txn.work);
    let preserved = base.join("preserved").join(&txn.job);
    let snapshots = base.join("snapshots").join(&txn.job);
    let mut kept = false;
    for (id, item) in &txn.retiring {
        let dest = preserved.join(id);
        let stage = work.join(format!("keep-{id}"));
        let Some(inode) = item.preserved_inode else {
            ensure!(
                directory(base, &dest)?.is_none(),
                "unexpected preservation {id}"
            );
            continue;
        };
        kept = true;
        if let Some(found) = directory(base, &stage)? {
            ensure!(
                !purging && found == inode,
                "unexpected preservation stage {id}"
            );
            mkdir(base, &preserved)?;
            publish(&stage, &dest)?;
        }
        ensure!(
            directory(base, &dest)? == Some(inode),
            "preservation collision or missing copy {id}"
        );
        let point = load_snapshot(base, &dest, true)?;
        ensure!(
            point.manifest == item.subset(),
            "preserved manifest changed for {id}"
        );
        verify(base, &point)?;
    }
    if !purging {
        if kept {
            fault("preserved")?;
        }
        for (id, item) in &txn.retiring {
            let original = snapshots.join(id);
            let retired = work.join(format!("retire-{id}"));
            if let Some(found) = directory(base, &original)? {
                ensure!(found == item.inode, "original snapshot changed for {id}");
                publish(&original, &retired)?;
            }
            ensure!(
                directory(base, &retired)? == Some(item.inode),
                "missing retired snapshot {id}"
            );
        }
        // Only this durable transition permits a partially removed tree.
        publish(&root.join(PENDING), &root.join(PURGING))?;
        fault("retired")?;
    }
    if let Some(inode) = directory(base, &work)? {
        ensure!(inode == txn.work_inode, "wrong retirement workspace");
        for (id, item) in &txn.retiring {
            let path = work.join(format!("retire-{id}"));
            if let Some(found) = directory(base, &path)? {
                ensure!(found == item.inode, "retirement collision for {id}");
                purge(base, &path, &item.original)?;
            }
        }
        fs::remove_dir(&work)?;
        sync_dir(&root)?;
    }
    fs::remove_file(root.join(PURGING))?;
    sync_dir(&root)
}

// Retired directories may have been captured read-only. Never change the
// permissions of a cataloged version or of an individual file.
fn purge(base: &Path, path: &Path, original: &Manifest) -> Result<()> {
    let data = path.join("data");
    if directory(base, &data)?.is_some() {
        for (relative, entry) in &original.entries {
            if entry.kind == Kind::Directory && entry.mode & 0o200 == 0 {
                let dir = data.join(relative);
                if directory(base, &dir)?.is_some() {
                    fs::set_permissions(dir, fs::Permissions::from_mode(entry.mode | 0o200))?;
                }
            }
        }
        // Reverse path order removes children first. Never recurse into an
        // unrecognized tree, even when resuming a partially completed purge.
        for (relative, entry) in original.entries.iter().rev() {
            let file = data.join(relative);
            if metadata(&file)?.is_some() {
                same_mount(base, &file)?;
                if entry.kind == Kind::Directory {
                    fs::remove_dir(file)?;
                } else {
                    fs::remove_file(file)?;
                }
            }
        }
        fs::remove_dir(data)?;
        sync_dir(path)?;
    }
    for name in ["manifest.json", "seal"] {
        let file = path.join(name);
        if metadata(&file)?.is_some() {
            same_mount(base, &file)?;
            fs::remove_file(file)?;
        }
    }
    fs::remove_dir(path)?;
    Ok(())
}

fn verify_partial(base: &Path, path: &Path, item: &Retirement) -> Result<()> {
    check_envelope(base, path)?;
    let data = path.join("data");
    let has_data = directory(base, &data)?.is_some();
    let manifest = path.join("manifest.json");
    let seal = path.join("seal");
    if has_data || metadata(&manifest)?.is_some() {
        ensure!(
            read_json::<Manifest>(&manifest)? == item.original,
            "retired manifest changed"
        );
    }
    if has_data || metadata(&seal)?.is_some() {
        ensure!(digest(&seal)? == item.seal_digest, "retired seal changed");
    }
    if has_data {
        let mut remaining = BTreeMap::new();
        for (relative, entry) in &item.original.entries {
            let file = data.join(relative);
            if let Some(meta) = metadata(&file)? {
                same_mount(base, &file)?;
                let mut expected = entry.clone();
                if entry.kind == Kind::Directory {
                    ensure!(meta.is_dir(), "retired directory replaced");
                    if meta.mode() & 0o200 != 0 {
                        expected.mode |= 0o200;
                    }
                }
                remaining.insert(relative.clone(), expected);
            }
        }
        storage::verify(&data, &remaining)?;
    }
    Ok(())
}

fn check_workspace(name: &str) -> Result<()> {
    check_name(name)?;
    ensure!(
        name.strip_prefix("txn-")
            .is_some_and(|suffix| !suffix.is_empty()),
        "invalid retirement workspace {name:?}"
    );
    Ok(())
}

fn read_transaction(base: &Path, job: &str, path: &Path) -> Result<Transaction> {
    let (checksum, txn): (String, Transaction) = read_json(path)?;
    ensure!(
        fingerprint(&txn)? == checksum,
        "invalid retirement journal checksum"
    );
    ensure!(
        txn.job == job && txn.repository == fs::metadata(base)?.ino(),
        "wrong retirement target"
    );
    check_workspace(&txn.work)?;
    ensure!(!txn.retiring.is_empty(), "empty retirement journal");
    Ok(txn)
}

pub fn recover(base: &Path, job: &str) -> Result<()> {
    check_name(job)?;
    let Some((txn, purging)) = pending_transaction(base)? else {
        return Ok(());
    };
    ensure!(
        txn.job == job,
        "recover the interrupted retirement for job {} first",
        txn.job
    );
    let root = base.join("retention").join(job);
    let work = root.join(&txn.work);
    // A previous rename may have completed just before a parent sync failed.
    // Re-establish durability before relying on either journal phase.
    sync_dir(&root)?;
    if let Some(found) = directory(base, &work)? {
        ensure!(found == txn.work_inode, "retirement workspace replaced");
        for child in fs::read_dir(&work)? {
            let name = child?.file_name();
            let name = name.to_str().context("invalid retirement entry")?;
            let expected = name
                .strip_prefix("retire-")
                .is_some_and(|id| txn.retiring.contains_key(id))
                || (!purging
                    && name
                        .strip_prefix("keep-")
                        .and_then(|id| txn.retiring.get(id))
                        .is_some_and(|item| item.preserved_inode.is_some()));
            ensure!(expected, "unexpected retirement entry {name}");
        }
    } else {
        ensure!(purging, "retirement workspace missing");
    }
    let points = all_snapshots(base)?;
    ensure!(
        inventory(txn.unchanged(&points))? == txn.unchanged,
        "retained references changed during cleanup"
    );
    for point in txn.unchanged(&points) {
        verify(base, point)?;
    }
    let last = txn
        .unchanged(&points)
        .filter(|p| p.manifest.job == job && !p.preserved)
        .map(|p| (p.manifest.created, &p.manifest.id))
        .last()
        .context("latest complete snapshot missing")?;
    // Check the whole transaction before resuming any destructive operation.
    for (id, item) in &txn.retiring {
        check_name(id)?;
        ensure!(
            item.original.id == *id
                && item.original.job == job
                && item.keep.is_empty() == item.preserved_inode.is_none(),
            "inconsistent retirement record"
        );
        ensure!(
            (item.original.created, id) < last,
            "cannot retire the latest complete snapshot"
        );
        ensure!(
            item.keep
                .iter()
                .all(|path| item.original.entries.contains_key(path)),
            "unexpected preservation path"
        );
        for (path, entry) in &item.original.entries {
            check_relative(path)?;
            ensure!(
                entry.policy != Policy::Archive || item.keep.contains(path),
                "missing archive commitment"
            );
        }
        let original = base.join("snapshots").join(job).join(id);
        let retired = work.join(format!("retire-{id}"));
        let source = directory(base, &original)?;
        let moved = directory(base, &retired)?;
        if purging {
            ensure!(source.is_none(), "retired snapshot {id} reappeared");
            if let Some(inode) = moved {
                ensure!(inode == item.inode, "retired snapshot {id} replaced");
                verify_partial(base, &retired, item)?;
            }
        } else {
            ensure!(
                source.is_some() != moved.is_some() && source.or(moved) == Some(item.inode),
                "ambiguous retirement source {id}"
            );
            let path = if source.is_some() { original } else { retired };
            let point = load_snapshot(base, &path, false)?;
            ensure!(
                point.manifest == item.original,
                "snapshot {id} changed during retirement"
            );
            verify(base, &point)?;
            let stage = work.join(format!("keep-{id}"));
            if let Some(inode) = directory(base, &stage)? {
                ensure!(
                    Some(inode) == item.preserved_inode,
                    "retirement stage replaced"
                );
                let kept = load_snapshot(base, &stage, true)?;
                ensure!(kept.manifest == item.subset(), "preservation stage changed");
                verify(base, &kept)?;
            }
        }
    }
    if !purging {
        sync_dir(&work)?;
        sync_dir(&base.join("snapshots").join(job))?;
        let published = base.join("preserved").join(job);
        if directory(base, &published)?.is_some() {
            sync_dir(&published)?;
        }
    }
    finish(base, &txn, purging)
}
