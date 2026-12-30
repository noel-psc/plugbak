//! PlugBak's Linux repository primitives. A caller holds the target lease across a mutation.
use anyhow::{Context, Result, ensure};
use openssl::sha::{Sha256, sha256};
use rustix::fs::{self as sys, Mode, OFlags, ResolveFlags};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub mod analysis;
pub mod archive;
pub mod disk;
pub mod kopia;
pub mod progress;
pub mod retention;
pub mod storage;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
pub enum Policy {
    Archive,
    Preserve { days: u32 },
    Snapshot { days: u32 },
    Exclude,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub path: PathBuf,
    #[serde(flatten)]
    pub policy: Policy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    File,
    Directory,
    Symlink,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub kind: Kind,
    pub size: u64,
    pub mtime_ns: i64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub digest: String,
    pub policy: Policy,
}

pub type Entries = BTreeMap<PathBuf, Entry>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub job: String,
    pub id: String,
    pub created: u64,
    pub entries: Entries,
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub path: PathBuf,
    pub manifest: Manifest,
    pub preserved: bool,
}

pub fn fault(point: &str) -> Result<()> {
    #[cfg(feature = "fault-injection")]
    if let Ok(failure) = std::env::var("PLUGBAK_FAULT") {
        if failure.strip_prefix("pause:") == Some(point) {
            eprintln!("PLUGBAK_VM_PAUSED:{point}");
            loop {
                std::thread::park();
            }
        }
        if failure.strip_prefix("exit:") == Some(point) {
            // Bypass destructors including TempDir cleanup, like an abruptly stopped worker.
            std::process::exit(86);
        }
        ensure!(failure != point, "injected I/O failure at {point}");
    }
    #[cfg(not(feature = "fault-injection"))]
    let _ = point;
    Ok(())
}

pub fn check_name(name: &str) -> Result<()> {
    ensure!(
        (1..=80).contains(&name.len())
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid identifier: {name:?}"
    );
    Ok(())
}

pub fn check_relative(path: &Path) -> Result<()> {
    let s = path.to_str().context("non-UTF8 path")?;
    ensure!(
        !s.contains('\0') && s.split('/').all(|p| !matches!(p, "" | "." | "..")),
        "unsafe relative path: {path:?}"
    );
    Ok(())
}

pub fn rule_for<'a>(rules: &'a [Rule], path: &Path) -> Option<&'a Policy> {
    rules
        .iter()
        .filter(|r| path.starts_with(&r.path))
        .max_by_key(|r| r.path.as_os_str().len())
        .map(|r| &r.policy)
}

pub fn validate_rules(rules: &[Rule]) -> Result<()> {
    let mut seen = BTreeSet::new();
    ensure!(
        rules.iter().any(|r| r.policy != Policy::Exclude),
        "no included directories"
    );
    for r in rules {
        check_relative(&r.path)?;
        ensure!(seen.insert(&r.path), "duplicate rule: {:?}", r.path);
    }
    Ok(())
}

pub fn hash(bytes: &[u8]) -> String {
    hex(sha256(bytes))
}

fn hex(digest: [u8; 32]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(64);
    for b in digest {
        write!(&mut s, "{b:02x}").unwrap();
    }
    s
}

fn open_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("open {path:?}"))?;
    ensure!(file.metadata()?.is_file(), "not a regular file: {path:?}");
    Ok(file)
}

pub fn digest_file(file: &File) -> Result<String> {
    fn signature(m: Metadata) -> (u64, i64, i64, i64, i64) {
        (
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    }
    let before = signature(file.metadata()?);
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    let mut offset = 0;
    while offset < before.0 {
        let n = file.read_at(&mut buf, offset)?;
        ensure!(n != 0, "file truncated while hashing");
        h.update(&buf[..n]);
        offset += n as u64;
    }
    ensure!(
        signature(file.metadata()?) == before,
        "file changed while hashing"
    );
    Ok(hex(h.finish()))
}

pub fn digest(path: &Path) -> Result<String> {
    digest_file(&open_file(path)?)
}

fn parent(path: &Path) -> Result<&Path> {
    path.parent().context("path has no parent")
}

pub fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)?
        .sync_all()
        .with_context(|| format!("sync {path:?}"))
}

const SAFE: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_XDEV)
    .union(ResolveFlags::NO_SYMLINKS);

/// Reject even same-device bind mounts. O_PATH|O_NOFOLLOW permits a final symlink as data.
pub fn same_mount(root: &Path, path: &Path) -> Result<()> {
    let rel = path.strip_prefix(root).context("outside authorized root")?;
    let dir = File::open(root)?;
    if !rel.as_os_str().is_empty() {
        check_relative(rel)?;
        let _pin = sys::openat2(
            &dir,
            rel,
            OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
            SAFE,
        )
        .with_context(|| format!("unsafe or inaccessible path: {path:?}"))?;
    }
    Ok(())
}

pub fn mkdir(root: &Path, path: &Path) -> Result<()> {
    let rel = path.strip_prefix(root).context("outside authorized root")?;
    if rel.as_os_str().is_empty() {
        return Ok(());
    }
    check_relative(rel)?;
    let mut dir = File::open(root)?;
    for part in rel.iter() {
        match sys::mkdirat(&dir, part, Mode::RWXU) {
            Ok(()) => dir.sync_all()?,
            Err(rustix::io::Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
        dir = File::from(sys::openat2(
            &dir,
            part,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY,
            Mode::empty(),
            SAFE,
        )?);
    }
    Ok(())
}

pub fn sync_tree(path: &Path) -> Result<()> {
    fn visit(root: &Path, path: &Path) -> Result<()> {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let child = entry.path();
            same_mount(root, &child)?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                visit(root, &child)?;
            } else if kind.is_file() {
                open_file(&child)?.sync_all()?;
            } else {
                ensure!(kind.is_symlink(), "unsupported file in repository");
            }
        }
        sync_dir(path)
    }
    visit(path, path)
}

pub fn publish(source: &Path, dest: &Path) -> Result<()> {
    sys::renameat_with(
        sys::CWD,
        source,
        sys::CWD,
        dest,
        sys::RenameFlags::NOREPLACE,
    )
    .with_context(|| format!("publish {dest:?}"))?;
    fault("renamed")?;
    sync_dir(parent(dest)?)?;
    if parent(dest)? != parent(source)? {
        sync_dir(parent(source)?)?;
    }
    Ok(())
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    store_json(path, value, false)
}

/// Publish already-sanitized host status with read permissions in place at rename.
pub fn write_public_json(path: &Path, value: &impl Serialize) -> Result<()> {
    store_json(path, value, true)
}

fn store_json(path: &Path, value: &impl Serialize, public: bool) -> Result<()> {
    let dir = parent(path)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    {
        let mut writer = std::io::BufWriter::new(file.as_file_mut());
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()?;
    }
    if public {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    file.as_file().sync_all()?;
    file.persist(path)?;
    sync_dir(dir)
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    serde_json::from_reader(std::io::BufReader::new(open_file(path)?))
        .with_context(|| format!("invalid record {path:?}"))
}

pub fn seal(stage: &Path, manifest: &Manifest) -> Result<()> {
    let path = stage.join("manifest.json");
    write_json(&path, manifest)?;
    write_json(&stage.join("seal"), &digest(&path)?)?;
    sync_tree(stage)
}

pub fn load_snapshot(base: &Path, path: &Path, preserved: bool) -> Result<Snapshot> {
    for p in [path.to_owned(), path.join("data")] {
        same_mount(base, &p)?;
        ensure!(
            p.symlink_metadata()?.is_dir(),
            "invalid snapshot directory: {p:?}"
        );
    }
    let meta = path.join("manifest.json");
    let seal = path.join("seal");
    same_mount(base, &meta)?;
    same_mount(base, &seal)?;
    let bytes = std::io::read_to_string(open_file(&meta)?)?;
    ensure!(
        hash(bytes.as_bytes()) == read_json::<String>(&seal)?,
        "manifest checksum mismatch at {path:?}"
    );
    let m: Manifest = serde_json::from_str(&bytes)?;
    check_name(&m.job)?;
    check_name(&m.id)?;
    validate_rules(&m.rules)?;
    for (rel, e) in &m.entries {
        check_relative(rel)?;
        if e.kind != Kind::Directory {
            ensure!(
                e.digest.len() == 64 && e.digest.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid digest"
            );
            ensure!(
                rule_for(&m.rules, rel) == Some(&e.policy) && e.policy != Policy::Exclude,
                "invalid protection record"
            );
        }
    }
    Ok(Snapshot {
        path: path.to_owned(),
        manifest: m,
        preserved,
    })
}

fn children(base: &Path, path: &Path) -> Result<Vec<String>> {
    if let Err(e) = path.symlink_metadata() {
        if e.kind() == std::io::ErrorKind::NotFound {
            return Ok(vec![]);
        }
        return Err(e.into());
    }
    same_mount(base, path)?;
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "expected directory {path:?}"
    );
    let mut names = vec![];
    for entry in fs::read_dir(path)? {
        let e = entry?;
        let name = e
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid directory name"))?;
        check_name(&name)?;
        ensure!(e.file_type()?.is_dir(), "foreign file in catalog");
        names.push(name);
    }
    Ok(names)
}

fn list(base: &Path, filter: Option<&str>) -> Result<Vec<Snapshot>> {
    let mut out = vec![];
    for (name, preserved) in [("snapshots", false), ("preserved", true)] {
        let dir = base.join(name);
        for job in children(base, &dir)? {
            if filter.is_some_and(|f| f != job) {
                continue;
            }
            let root = dir.join(&job);
            for id in children(base, &root)? {
                let point = load_snapshot(base, &root.join(&id), preserved)?;
                ensure!(
                    point.manifest.id == id && point.manifest.job == job,
                    "misplaced snapshot"
                );
                out.push(point);
            }
        }
    }
    out.sort_by(|a, b| {
        let (a, b) = (&a.manifest, &b.manifest);
        (&a.job, a.created, &a.id).cmp(&(&b.job, b.created, &b.id))
    });
    Ok(out)
}

pub fn catalog(base: &Path, job: &str) -> Result<Vec<Snapshot>> {
    check_name(job)?;
    list(base, Some(job))
}

pub fn all_snapshots(base: &Path) -> Result<Vec<Snapshot>> {
    list(base, None)
}
