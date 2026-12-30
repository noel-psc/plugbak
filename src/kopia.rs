//! Kopia 0.23 filesystem repositories. The caller holds the volume lease for each operation.
use crate::{check_name, check_relative, digest, digest_file, publish, read_json, same_mount};
use anyhow::{Context, Result, ensure};
use rustix::fs::{self as sys, Mode, OFlags, ResolveFlags};
use serde::{Deserialize, Serialize, de::IgnoredAny};
use serde_json::Value;
use std::{
    fs::{File, Permissions},
    os::{
        fd::AsRawFd,
        unix::{fs::PermissionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::{Builder, TempDir};

#[derive(Clone, Debug)]
pub struct Kopia {
    pub config: PathBuf,
    pub source: PathBuf,
    pub sample: PathBuf,
}

// Only forward local storage options and client identity. A persisted list or
// content cache could hide missing data on the volume being checked.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Connection {
    username: String,
    hostname: String,
    storage: Storage,
    #[serde(default)]
    readonly: bool,
    #[serde(skip_serializing)]
    api_server: Option<IgnoredAny>,
    #[serde(default, skip_serializing)]
    permissive_cache_loading: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    throttling_limits: Option<Value>,
}

#[derive(Deserialize, Serialize)]
struct Storage {
    #[serde(rename = "type")]
    kind: String,
    config: Filesystem,
}

#[derive(Deserialize, Serialize)]
struct Filesystem {
    path: PathBuf,
    #[serde(flatten)]
    options: serde_json::Map<String, Value>,
}

struct Repository<'a> {
    job: &'a Kopia,
    connection: Connection,
    session: TempDir,
    directory: File,
}

fn fd_path(directory: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()))
}

fn inherit(command: &mut Command, directory: &File) {
    let fd = directory.as_raw_fd();
    // SAFETY: only async-signal-safe fcntl runs between fork and exec. The
    // caller holds the directory through output(), only this child inherits it.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn absolute(path: &Path) -> Result<()> {
    let relative = path
        .strip_prefix("/")
        .context("expected absolute Kopia path")?;
    if !relative.as_os_str().is_empty() {
        check_relative(relative)?;
    }
    Ok(())
}

impl Kopia {
    fn connection(&self) -> Result<Connection> {
        absolute(&self.source)?;
        absolute(&self.config)?;
        check_relative(&self.sample)?;
        let c: Connection = read_json(&self.config)?;
        ensure!(
            c.storage.kind == "filesystem" && c.api_server.is_none() && !c.permissive_cache_loading,
            "Kopia requires a local filesystem repository"
        );
        ensure!(
            !c.username.is_empty() && !c.hostname.is_empty(),
            "missing Kopia client identity"
        );
        // Go's JSON decoder also recognizes case variants of field names.
        ensure!(
            !c.storage
                .config
                .options
                .keys()
                .any(|k| k.eq_ignore_ascii_case("path")),
            "ambiguous Kopia storage path"
        );
        absolute(&c.storage.config.path)?;
        Ok(c)
    }

    pub fn validate(&self) -> Result<()> {
        self.connection().map(drop)
    }

    fn open(&self, root: &Path) -> Result<Repository<'_>> {
        let mut connection = self.connection()?;
        let path = &connection.storage.config.path;
        // Match against the physical location, then keep using the inherited
        // volume descriptor even if the mountpoint is replaced during Kopia.
        let relative = path
            .strip_prefix(root.canonicalize()?)
            .context("Kopia repository outside checked volume")?;
        same_mount(root, &root.join(relative))?;
        let volume = File::open(root)?;
        let directory = if relative.as_os_str().is_empty() {
            volume
        } else {
            File::from(
                sys::openat2(
                    &volume,
                    relative,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                    Mode::empty(),
                    ResolveFlags::BENEATH | ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS,
                )
                .context("opening Kopia storage on checked volume")?,
            )
        };
        connection.storage.config.path = fd_path(&directory);
        let session = Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        serde_json::to_writer(
            File::create_new(session.path().join("repository.config"))?,
            &connection,
        )?;
        Ok(Repository {
            job: self,
            connection,
            session,
            directory,
        })
    }

    pub fn backup(&self, root: &Path, run_id: &str) -> Result<String> {
        check_name(run_id)?;
        let repo = self.open(root)?;
        let tag = format!("--tags=plugbak:{run_id}");
        if let Some(previous) = repo.tagged(&tag, run_id)? {
            repo.verify(&previous.id)?;
            return Ok(previous.id);
        }
        ensure!(!repo.connection.readonly, "Kopia repository is read-only");
        ensure!(
            self.source.is_dir() && self.source.canonicalize()? == self.source,
            "invalid Kopia source directory"
        );
        let created: Manifest = repo.json(
            repo.command()
                .args([
                    "snapshot",
                    "create",
                    "--json",
                    "--fail-fast",
                    "--force-disable-actions",
                    "--no-send-snapshot-report",
                    &tag,
                ])
                .arg(&self.source),
        )?;
        let object = repo.check(&created, Some(run_id), false)?;
        let committed = repo
            .tagged(&tag, run_id)?
            .context("Kopia manifest was not committed")?;
        ensure!(
            committed.id == created.id && committed.root.obj == object,
            "Kopia committed a different snapshot"
        );
        Ok(committed.id)
    }

    pub fn drill(&self, root: &Path, id: &str) -> Result<()> {
        let repo = self.open(root)?;
        let restored = repo.recover(id, &self.sample, repo.session.path())?;
        let sample = File::from(
            sys::openat2(
                sys::CWD,
                self.source.join(&self.sample),
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )
            .context("opening Kopia drill sample")?,
        );
        ensure!(
            sample.metadata()?.is_file() && digest_file(&sample)? == digest(&restored)?,
            "restored Kopia sample differs from source"
        );
        repo.verify(id)
    }

    pub fn restore(
        &self,
        root: &Path,
        id: &str,
        relative: &Path,
        destination: &Path,
    ) -> Result<()> {
        check_relative(relative)?;
        let destination = std::path::absolute(destination)?;
        absolute(&destination)?;
        let parent = destination.parent().context("missing restore directory")?;
        let parent = File::from(
            sys::openat2(
                sys::CWD,
                parent,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )
            .context("unsafe or missing restore directory")?,
        );
        let pinned = fd_path(&parent);
        let target = pinned.join(
            destination
                .file_name()
                .context("missing restore filename")?,
        );
        ensure!(
            matches!(target.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
            "restore destination exists or is inaccessible: {destination:?}"
        );
        let repo = self.open(root)?;
        let stage = Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&pinned)?;
        let file = repo.recover(id, relative, stage.path())?;
        publish(&file, &target)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    id: String,
    source: Source,
    #[serde(default)]
    incomplete: String,
    tags: Option<Value>,
    #[serde(rename = "rootEntry")]
    root: Root,
    stats: Option<Stats>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Source {
    host: String,
    user_name: String,
    path: PathBuf,
}

#[derive(Deserialize)]
struct Root {
    #[serde(rename = "type")]
    kind: String,
    obj: String,
    summ: Option<Summary>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    #[serde(default)]
    incomplete: String,
    num_failed: u64,
    #[serde(default)]
    num_ignored_errors: u64,
    #[serde(default)]
    errors: Vec<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stats {
    error_count: u64,
    ignored_error_count: u64,
}

#[derive(Deserialize)]
struct Directory {
    stream: String,
    entries: Vec<Child>,
}

#[derive(Deserialize)]
struct Child {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    obj: String,
    #[serde(default)]
    size: u64,
}

impl Repository<'_> {
    fn command(&self) -> Command {
        let mut cmd = Command::new("kopia");
        inherit(&mut cmd, &self.directory);
        cmd.stdin(Stdio::null())
            .arg("--config-file")
            .arg(self.session.path().join("repository.config"))
            .args([
                "--no-use-keyring",
                "--no-persist-credentials",
                "--no-auto-maintenance",
                "--no-progress",
                "--disable-file-logging",
                "--disable-content-log",
                "--log-level=error",
            ]);
        cmd
    }

    fn run(&self, command: &mut Command) -> Result<Vec<u8>> {
        let out = command.output().context("starting Kopia")?;
        // With progress disabled and log-level=error, diagnostics are failures.
        ensure!(
            out.status.success() && out.stderr.iter().all(u8::is_ascii_whitespace),
            "Kopia {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(out.stdout)
    }

    fn json<T: serde::de::DeserializeOwned>(&self, command: &mut Command) -> Result<T> {
        serde_json::from_slice(&self.run(command)?).context("invalid Kopia JSON")
    }

    fn list(&self) -> Command {
        let mut cmd = self.command();
        cmd.args([
            "snapshot",
            "list",
            "--json",
            "--all",
            // Never treat a periodic checkpoint as a completed retry.
            "--no-incomplete",
            "--show-identical",
            "--no-retention",
        ]);
        cmd
    }

    fn tagged(&self, tag: &str, run_id: &str) -> Result<Option<Manifest>> {
        let mut records: Vec<Manifest> = self.json(self.list().arg(tag))?;
        ensure!(records.len() <= 1, "ambiguous Kopia run {run_id}");
        let record = records.pop();
        if let Some(m) = &record {
            self.check(m, Some(run_id), true)?;
        }
        Ok(record)
    }

    fn check<'a>(&self, m: &'a Manifest, run: Option<&str>, stored: bool) -> Result<&'a str> {
        ensure!(
            m.id.len() == 32 && m.id.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid Kopia manifest ID"
        );
        ensure!(
            m.source.host == self.connection.hostname
                && m.source.user_name == self.connection.username
                && m.source.path == self.job.source,
            "Kopia snapshot belongs to another source"
        );
        if let Some(run) = run {
            ensure!(
                m.tags.as_ref().is_some_and(|t| t["tag:plugbak"] == run),
                "wrong Kopia run tag"
            );
        }
        let summary = m
            .root
            .summ
            .as_ref()
            .context("missing Kopia directory summary")?;
        ensure!(
            m.root.kind == "d"
                && !m.root.obj.is_empty()
                && m.incomplete.is_empty()
                && summary.incomplete.is_empty(),
            "incomplete Kopia snapshot"
        );
        ensure!(
            summary.num_failed == 0 && summary.num_ignored_errors == 0 && summary.errors.is_empty(),
            "Kopia reported file errors"
        );
        // v0.23.1 omits stats on create but always returns them on list.
        if let Some(stats) = &m.stats {
            ensure!(
                stats.error_count == 0 && stats.ignored_error_count == 0,
                "Kopia reported snapshot errors"
            );
        } else {
            ensure!(!stored, "missing committed Kopia statistics");
        }
        Ok(&m.root.obj)
    }

    fn selected(&self, id: &str) -> Result<Manifest> {
        let records: Vec<Manifest> = self.json(&mut self.list())?;
        let mut matching = records.into_iter().filter(|m| m.id == id);
        let selected = matching.next().context("Kopia manifest was not found")?;
        ensure!(matching.next().is_none(), "ambiguous Kopia manifest ID");
        self.check(&selected, None, true)?;
        Ok(selected)
    }

    // Inspect only directory objects. Calling restore on an unchecked path
    // could extract an entire tree when the user asked for one file.
    fn file_size(&self, root: String, relative: &Path) -> Result<u64> {
        let mut object = root;
        let mut parts = relative.iter().peekable();
        while let Some(name) = parts.next() {
            ensure!(
                !object.is_empty() && object.bytes().all(|c| c.is_ascii_alphanumeric()),
                "invalid Kopia directory object"
            );
            let dir: Directory = self.json(self.command().args(["show", &object]))?;
            ensure!(
                dir.stream == "kopia:directory",
                "expected a Kopia directory"
            );
            let mut entries = dir
                .entries
                .into_iter()
                .filter(|entry| name == entry.name.as_str());
            let entry = entries.next().context("file absent from snapshot")?;
            ensure!(entries.next().is_none(), "ambiguous Kopia entry");
            if parts.peek().is_none() {
                ensure!(entry.kind == "f", "only regular files can be restored");
                return Ok(entry.size);
            }
            ensure!(entry.kind == "d", "Kopia path crosses a non-directory");
            object = entry.obj;
        }
        anyhow::bail!("missing restore path")
    }

    fn recover(&self, id: &str, relative: &Path, stage: &Path) -> Result<PathBuf> {
        let selected = self.selected(id)?;
        let size = self.file_size(selected.root.obj, relative)?;
        let directory = File::open(stage)?;
        let mut cmd = self.command();
        inherit(&mut cmd, &directory);
        self.run(
            cmd.args([
                "restore",
                "--mode=local",
                "--no-ignore-errors",
                "--flush-files",
                "--no-overwrite-files",
                "--no-overwrite-symlinks",
                "--no-overwrite-directories",
            ])
            .arg(Path::new(id).join(relative))
            .arg(fd_path(&directory).join("file")),
        )?;
        let path = stage.join("file");
        let meta = path
            .symlink_metadata()
            .context("Kopia did not produce the requested file")?;
        ensure!(
            meta.is_file() && meta.len() == size,
            "incomplete Kopia file restore"
        );
        Ok(path)
    }

    fn verify(&self, id: &str) -> Result<()> {
        let report: Value = self.json(self.command().args([
            "snapshot",
            "verify",
            "--json",
            "--verify-files-percent=1",
            id,
        ]))?;
        ensure!(
            report["errorCount"] == 0
                && report["stats"]["processedObjectCount"]
                    .as_u64()
                    .is_some_and(|n| n > 0),
            "Kopia could not verify snapshot {id}"
        );
        Ok(())
    }
}
