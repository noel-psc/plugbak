//! Space accounting is read-only. A repeated digest is not evidence of freeable blocks.
use crate::{Kind, archive::Store, check_name, children, disk::btrfs_identity, load_snapshot};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

#[derive(Debug, Serialize)]
pub struct Filesystem {
    pub capacity_bytes: u64,
    pub available_bytes: u64,
    pub is_btrfs: bool,
    pub btrfs: Option<Allocation>,
}

#[derive(Debug, Serialize)]
pub struct Allocation {
    pub allocated_bytes: u64,
    pub used_bytes: u64,
    pub unallocated_bytes: Option<u64>,
    pub data: Group,
    pub metadata: Group,
    pub system: Group,
}

#[derive(Debug, Serialize)]
pub struct Group {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub disk_total: u64,
    pub disk_used: u64,
}

fn group(path: &Path) -> Result<Group> {
    let counter =
        |field: &str| -> Result<u64> { Ok(fs::read_to_string(path.join(field))?.trim().parse()?) };
    let g = Group {
        total_bytes: counter("total_bytes")?,
        used_bytes: counter("bytes_used")?,
        disk_total: counter("disk_total")?,
        disk_used: counter("disk_used")?,
    };
    ensure!(
        g.total_bytes >= g.used_bytes && g.disk_total >= g.disk_used,
        "inconsistent block group counters"
    );
    Ok(g)
}

fn allocation(dir: &File, capacity: u64) -> Result<Allocation> {
    let (members, bytes) = btrfs_identity(dir)?;
    let mut uuid = String::with_capacity(36);
    for (i, b) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            uuid.push('-');
        }
        write!(&mut uuid, "{b:02x}")?;
    }
    let root = Path::new("/sys/fs/btrfs").join(uuid).join("allocation");
    let data = group(&root.join("data"))?;
    let metadata = group(&root.join("metadata"))?;
    let system = group(&root.join("system"))?;
    let allocated_bytes = data.disk_total + metadata.disk_total + system.disk_total;
    let used_bytes = data.disk_used + metadata.disk_used + system.disk_used;
    // Only subtract physical allocation from statvfs capacity where the
    // units agree. Multi-device and replicated data profiles may differ.
    let unallocated_bytes = if members == 1 && data.disk_total == data.total_bytes {
        capacity.checked_sub(allocated_bytes)
    } else {
        None
    };
    Ok(Allocation {
        allocated_bytes,
        used_bytes,
        unallocated_bytes,
        data,
        metadata,
        system,
    })
}

pub fn filesystem(path: &Path) -> Result<Filesystem> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)
        .context("cannot open directory for analysis")?;
    let stats = rustix::fs::fstatvfs(&dir)?;
    let capacity_bytes = stats
        .f_frsize
        .checked_mul(stats.f_blocks)
        .context("capacity overflow")?;
    let available_bytes = stats
        .f_frsize
        .checked_mul(stats.f_bavail)
        .context("available space overflow")?;
    ensure!(
        capacity_bytes > 0 && available_bytes <= capacity_bytes,
        "unknown filesystem capacity"
    );
    let is_btrfs = rustix::fs::fstatfs(&dir)?.f_type as u32 == libc::BTRFS_SUPER_MAGIC as u32;
    // Restricted containers may have statvfs access but no Btrfs sysfs counters.
    let btrfs = if is_btrfs {
        allocation(&dir, capacity_bytes).ok()
    } else {
        None
    };
    Ok(Filesystem {
        capacity_bytes,
        available_bytes,
        is_btrfs,
        btrfs,
    })
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ArchiveSummary {
    pub restore_points: usize,
    pub preserved_points: usize,
    pub current_logical_bytes: u64,
    pub history_logical_bytes: u64,
    pub unique_content_bytes: u64,
    pub repeated_logical_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directories: Option<BTreeMap<String, u64>>,
}

fn add(total: &mut u64, bytes: u64) -> Result<()> {
    *total = total.checked_add(bytes).context("logical size overflow")?;
    Ok(())
}

/// Process one sealed manifest at a time. Never follow file paths or read live sources.
pub fn archive(store: &Store<'_>, by_directory: bool) -> Result<ArchiveSummary> {
    let base = store.checked_base()?;
    check_name(store.job)?;
    let mut report = ArchiveSummary {
        directories: by_directory.then(BTreeMap::new),
        ..ArchiveSummary::default()
    };
    let mut latest = None;
    let mut seen = HashSet::new();
    let mut ids = HashSet::new();
    let mut total = 0;
    for (name, preserved) in [("snapshots", false), ("preserved", true)] {
        let parent = base.join(name).join(store.job);
        for id in children(&base, &parent)? {
            ensure!(
                ids.insert(id.clone()),
                "unfinished retirement; retry the owner job"
            );
            let m = load_snapshot(&base, &parent.join(&id), preserved)?.manifest;
            ensure!(m.job == store.job && m.id == id, "misplaced snapshot");
            let mut bytes = 0;
            for (path, entry) in m.entries {
                if entry.kind != Kind::File {
                    continue;
                }
                add(&mut bytes, entry.size)?;
                if seen.insert((entry.size, entry.digest)) {
                    add(&mut report.unique_content_bytes, entry.size)?;
                }
                if let Some(dirs) = &mut report.directories {
                    let key = path
                        .iter()
                        .next()
                        .and_then(|name| name.to_str())
                        .context("invalid manifest path")?;
                    add(dirs.entry(key.to_owned()).or_default(), entry.size)?;
                }
            }
            add(&mut total, bytes)?;
            if preserved {
                report.preserved_points += 1;
            } else {
                report.restore_points += 1;
                let stamp = (m.created, id);
                if latest.as_ref().is_none_or(|v| stamp > *v) {
                    latest = Some(stamp);
                    report.current_logical_bytes = bytes;
                }
            }
        }
    }
    report.history_logical_bytes = total - report.current_logical_bytes;
    report.repeated_logical_bytes = total - report.unique_content_bytes;
    Ok(report)
}
