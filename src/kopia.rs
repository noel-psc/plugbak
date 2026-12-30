//! Kopia 0.23 filesystem repositories. The caller holds the volume lease for each operation.
use crate::{
    SAFE, check_name, check_relative, digest, digest_file, disk::Volume, publish, read_json,
    sync_dir,
};
use anyhow::{Context, Result, ensure};
use rustix::fs::{self as sys, Mode, OFlags, ResolveFlags};
use serde::{Deserialize, Serialize, de::IgnoredAny};
use serde_json::Value;
use std::{
    fs::{File, Permissions},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::{Builder, NamedTempFile, TempDir};

#[derive(Clone, Debug)]
pub struct Kopia {
    pub config: PathBuf,
    pub source: PathBuf,
    pub sample: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Committed {
    pub id: String,
    /// UNIX seconds of the stored snapshot's startTime, including on retries.
    pub created: u64,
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

// The host keeps this record independently of both the removable repository
// and Kopia's own config (which can be regenerated when reconnecting).
#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Binding {
    path: PathBuf,
    unique_id: String,
}

fn storage(vol: &Volume, path: &Path) -> Result<File> {
    let relative = path
        .strip_prefix(vol.root().canonicalize()?)
        .context("Kopia repository outside checked volume")?;
    let root = File::open(vol.root())?;
    if relative.as_os_str().is_empty() {
        return Ok(root);
    }
    Ok(File::from(
        sys::openat2(
            root,
            relative,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            SAFE,
        )
        .context("opening Kopia storage on checked volume")?,
    ))
}

// Kopia 0.23.1 exposes the same 32 bytes as `repository status`'s uniqueIDHex
// in the public format blob. No password or cached repository connection needed.
fn repository_id(directory: &File) -> Result<String> {
    #[derive(Deserialize)]
    struct Format {
        tool: String,
        #[serde(rename = "uniqueID")]
        unique_id: String,
        #[serde(flatten)]
        other: std::collections::BTreeMap<String, IgnoredAny>,
    }
    let file = File::from(
        sys::openat2(
            directory,
            "kopia.repository.f",
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
            SAFE,
        )
        .context("opening Kopia repository format")?,
    );
    ensure!(
        file.metadata()?.is_file(),
        "invalid Kopia repository format file"
    );
    let format: Format = serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|_| anyhow::anyhow!("invalid Kopia repository format"))?;
    let id = format.unique_id;
    ensure!(
        format.tool == "https://github.com/kopia/kopia"
            && !format
                .other
                .keys()
                .any(|k| k.eq_ignore_ascii_case("uniqueID"))
            && id.len() == 44
            && id.ends_with('=')
            && id.as_bytes()[..43]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/')),
        "invalid Kopia repository identity"
    );
    Ok(id)
}

struct Repository<'a> {
    job: &'a Kopia,
    vol: &'a Volume<'a>,
    binding: Binding,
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

    fn binding_path(&self, vol: &Volume) -> Result<PathBuf> {
        ensure!(
            self.config.canonicalize()? == self.config
                && !self.config.starts_with(vol.root().canonicalize()?),
            "keep the Kopia configuration on the host outside the target, without symlinks"
        );
        let mut path = self.config.as_os_str().to_owned();
        path.push(".plugbak-id");
        Ok(path.into())
    }

    pub fn enroll(&self, vol: &Volume) -> Result<()> {
        vol.check()?;
        let path = self.connection()?.storage.config.path;
        let directory = storage(vol, &path)?;
        let binding = Binding {
            path,
            unique_id: repository_id(&directory)?,
        };
        let record = self.binding_path(vol)?;
        let parent = record
            .parent()
            .context("missing Kopia configuration directory")?;
        match record.symlink_metadata() {
            Ok(_) => ensure!(
                read_json::<Binding>(&record)? == binding,
                "Kopia repository differs from enrollment"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut temp = NamedTempFile::new_in(parent)?;
                serde_json::to_writer(&mut temp, &binding)?;
                temp.as_file().sync_all()?;
                vol.check()?;
                temp.persist_noclobber(&record)?;
            }
            Err(e) => return Err(e.into()),
        }
        sync_dir(parent)
    }

    fn open<'a>(&'a self, vol: &'a Volume) -> Result<Repository<'a>> {
        let mut connection = self.connection()?;
        let binding: Binding = read_json(&self.binding_path(vol)?)
            .context("missing or unreadable Kopia enrollment")?;
        ensure!(
            binding.path == connection.storage.config.path,
            "Kopia storage path differs from enrollment"
        );
        let directory = storage(vol, &binding.path)?;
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
            vol,
            binding,
            connection,
            session,
            directory,
        })
    }

    pub fn backup(&self, vol: &Volume, run_id: &str) -> Result<Committed> {
        check_name(run_id)?;
        let repo = self.open(vol)?;
        let tag = format!("--tags=plugbak:{run_id}");
        if let Some(previous) = repo.tagged(&tag, run_id)? {
            let committed = previous.into_commit()?;
            repo.verify(&committed.id)?;
            return Ok(committed);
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
        committed.into_commit()
    }

    pub fn drill(&self, vol: &Volume, id: &str) -> Result<()> {
        let repo = self.open(vol)?;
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
        vol: &Volume,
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
        let repo = self.open(vol)?;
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
    start_time: String,
    source: Source,
    #[serde(default)]
    incomplete: String,
    tags: Option<Value>,
    #[serde(rename = "rootEntry")]
    root: Root,
    stats: Option<Stats>,
}

impl Manifest {
    fn into_commit(self) -> Result<Committed> {
        let time = chrono::DateTime::parse_from_rfc3339(&self.start_time)
            .context("invalid Kopia snapshot time")?;
        Ok(Committed {
            id: self.id,
            created: time
                .timestamp()
                .try_into()
                .context("Kopia snapshot predates UNIX epoch")?,
        })
    }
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

    fn check_storage(&self) -> Result<()> {
        // The child uses the pinned directory. Also reject a path which no
        // longer names that directory, even if the old descriptor still works.
        let current = storage(self.vol, &self.binding.path)?;
        let here = current.metadata()?;
        let pinned = self.directory.metadata()?;
        ensure!(
            here.dev() == pinned.dev()
                && here.ino() == pinned.ino()
                && repository_id(&current)? == self.binding.unique_id,
            "Kopia repository differs from enrollment"
        );
        Ok(())
    }

    fn run(&self, command: &mut Command) -> Result<Vec<u8>> {
        self.vol.inherit(command)?;
        self.check_storage()?;
        let out = command.output().context("starting Kopia")?;
        // With progress disabled and log-level=error, diagnostics are failures.
        // Do not pass raw CLI output through to job status or notifications.
        ensure!(out.status.success(), "Kopia exited with {}", out.status);
        ensure!(
            out.stderr.iter().all(u8::is_ascii_whitespace),
            "Kopia reported an error"
        );
        self.vol.check()?;
        self.check_storage()?;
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
            "--no-incomplete",
            "--show-identical",
            "--no-retention",
        ]);
        cmd
    }

    fn tagged(&self, tag: &str, run_id: &str) -> Result<Option<Manifest>> {
        let mut records: Vec<Manifest> = self.json(self.list().arg(tag))?;
        // In 0.23.1 even --no-incomplete can list a partial upload in JSON.
        // It is safe to redo that work, never to adopt it as the commit.
        records.retain(|m| m.incomplete.is_empty());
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
