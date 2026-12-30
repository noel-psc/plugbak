use crate::{
    Entries, Entry, Kind, Policy, Rule, Snapshot, check_relative, digest_file, hash,
    progress::{Meter, Phase, Progress},
    rule_for,
};
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{
    AtFlags, CWD, Mode, OFlags, RenameFlags, ResolveFlags, ioctl_ficlone, mkdirat, open, openat2,
    readlinkat, renameat_with, unlinkat,
};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn directory(path: &Path) -> Result<File> {
    let flags = OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::RDONLY;
    Ok(
        openat2(CWD, path, flags, Mode::empty(), ResolveFlags::NO_SYMLINKS)
            .with_context(|| format!("open directory {}", path.display()))?
            .into(),
    )
}

// Keep the checked inode open. O_PATH | O_NOFOLLOW can name a symlink itself,
// while RESOLVE_NO_SYMLINKS still rejects links in its ancestors.
fn beneath(root: &File, path: &Path, flags: OFlags) -> Result<File> {
    let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS;
    let mode = if flags.contains(OFlags::CREATE) {
        Mode::RUSR | Mode::WUSR
    } else {
        Mode::empty()
    };
    Ok(openat2(root, path, flags | OFlags::CLOEXEC, mode, resolve)
        .with_context(|| format!("open {}", path.display()))?
        .into())
}

// The volume owner may supply a pinned mount as /proc/self/fd/N. Only that
// prefix is a trusted magic link. Resolve its suffix like any archive path.
fn archive_directory(path: &Path) -> Result<File> {
    let prefix = Path::new("/proc/self/fd");
    let Ok(rest) = path.strip_prefix(prefix) else {
        return directory(path);
    };
    let mut parts = rest.components();
    let number = parts.next().context("missing volume fd")?.as_os_str();
    ensure!(
        number.as_encoded_bytes().iter().all(u8::is_ascii_digit),
        "invalid volume fd"
    );
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let volume = File::from(open(prefix.join(number), flags, Mode::empty())?);
    if parts.as_path().as_os_str().is_empty() {
        return Ok(volume);
    }
    beneath(&volume, parts.as_path(), flags)
}

fn inspect(root: &File, path: &Path, policy: &Policy, archived: bool) -> Result<Entry> {
    let node = beneath(root, path, OFlags::PATH | OFlags::NOFOLLOW)?;
    let meta = node.metadata()?;
    ensure!(
        !archived || meta.is_dir() || meta.nlink() == 1,
        "shared inode: {}",
        path.display()
    );
    let (kind, digest) = if meta.is_file() {
        (Kind::File, digest_file(&File::open(fd_path(&node))?)?)
    } else if meta.is_symlink() {
        (
            Kind::Symlink,
            hash(readlinkat(&node, "", Vec::new())?.as_bytes()),
        )
    } else if meta.is_dir() {
        (Kind::Directory, String::new())
    } else {
        bail!("unsupported file type: {}", path.display());
    };
    // Directory layout and timestamps depend on the filesystem and the subset copied.
    let (size, mtime_ns) = if meta.is_dir() {
        (0, 0)
    } else {
        let ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
        (meta.len(), ns.try_into().context("timestamp out of range")?)
    };
    Ok(Entry {
        kind,
        size,
        mtime_ns,
        mode: meta.mode() & 0o7777,
        uid: meta.uid(),
        gid: meta.gid(),
        digest,
        policy: policy.clone(),
    })
}

fn children(root: &File, path: &Path) -> Result<fs::ReadDir> {
    let dir = beneath(root, path, OFlags::RDONLY | OFlags::DIRECTORY)?;
    Ok(fs::read_dir(fd_path(&dir))?)
}

pub fn scan(source: &Path, rules: &[Rule]) -> Result<Entries> {
    scan_with_progress(source, rules, None)
}

pub(crate) fn scan_with_progress(
    source: &Path,
    rules: &[Rule],
    report: Option<&mut dyn FnMut(Progress)>,
) -> Result<Entries> {
    let mut meter = report.map(|r| Meter::start(r, Phase::Scanning, None));
    crate::validate_rules(rules)?;
    let root = directory(source)?;
    let mut entries = Entries::new();
    let mut pending = Vec::new();
    // Start at each declared directory, even under an excluded parent. Avoid
    // enumerating unrelated siblings simply to find the configured roots.
    for rule in rules.iter().filter(|r| r.policy != Policy::Exclude) {
        for path in rule
            .path
            .ancestors()
            .take_while(|p| !p.as_os_str().is_empty())
        {
            if entries.contains_key(path) {
                break;
            }
            let policy = rule_for(rules, path).unwrap_or(&Policy::Exclude);
            let entry = inspect(&root, path, policy, false)?;
            ensure!(
                entry.kind == Kind::Directory,
                "invalid source directory: {}",
                path.display()
            );
            if *policy != Policy::Exclude {
                pending.push(path.to_owned());
            }
            entries.insert(path.to_owned(), entry);
        }
    }
    while let Some(dir) = pending.pop() {
        for child in children(&root, &dir)? {
            let path = dir.join(child?.file_name());
            check_relative(&path)?;
            let policy = rule_for(rules, &path).context("missing directory policy")?;
            if *policy == Policy::Exclude || entries.contains_key(&path) {
                continue;
            }
            let entry = inspect(&root, &path, policy, false)?;
            if entry.kind == Kind::Directory {
                pending.push(path.clone());
            } else if entry.kind == Kind::File
                && let Some(meter) = &mut meter
            {
                meter.advance(1);
            }
            entries.insert(path, entry);
        }
    }
    if let Some(meter) = meter {
        meter.finish();
    }
    Ok(entries)
}

fn verify_entry(root: &File, path: &Path, entry: &Entry) -> Result<()> {
    let actual = inspect(root, path, &entry.policy, true)?;
    ensure!(actual == *entry, "archive mismatch: {}", path.display());
    Ok(())
}

fn verify_tree(
    root: &File,
    entries: &Entries,
    report: Option<&mut dyn FnMut(Progress)>,
) -> Result<()> {
    let mut meter = report.map(|r| {
        let files = entries.values().filter(|e| e.kind == Kind::File).count() as u64;
        Meter::start(r, Phase::Verifying, Some(files))
    });
    let mut pending = vec![PathBuf::new()];
    let mut count = 0;
    while let Some(dir) = pending.pop() {
        let listing = if dir.as_os_str().is_empty() {
            fs::read_dir(fd_path(root))?
        } else {
            children(root, &dir)?
        };
        for child in listing {
            let path = dir.join(child?.file_name());
            let entry = entries
                .get(&path)
                .with_context(|| format!("unexpected archive path: {}", path.display()))?;
            verify_entry(root, &path, entry)?;
            if entry.kind == Kind::Directory {
                pending.push(path);
            } else if entry.kind == Kind::File
                && let Some(meter) = &mut meter
            {
                meter.advance(1);
            }
            count += 1;
        }
    }
    ensure!(count == entries.len(), "missing archive entries");
    if let Some(meter) = meter {
        meter.finish();
    }
    Ok(())
}

pub fn verify(data: &Path, entries: &Entries) -> Result<()> {
    verify_with_progress(data, entries, None)
}

pub(crate) fn verify_with_progress(
    data: &Path,
    entries: &Entries,
    report: Option<&mut dyn FnMut(Progress)>,
) -> Result<()> {
    verify_tree(&archive_directory(data)?, entries, report)
}

fn read_progress(output: impl Read, meter: &mut Meter<'_>) -> std::io::Result<()> {
    let mut reader = BufReader::new(output);
    let mut row = Vec::new();
    // progress2 overwrites one line. Read through '%' to get the current byte
    // count immediately, without waiting for the next refresh or a newline.
    while reader.read_until(b'%', &mut row)? != 0 {
        if let Ok(text) = std::str::from_utf8(&row)
            && text.ends_with('%')
            && let Some(line) = text.rsplit(['\r', '\n']).next()
            && let Some(bytes) = line.split_ascii_whitespace().next()
            && let Ok(offset) = bytes.trim_end_matches('B').parse()
        {
            meter.partial(offset);
        }
        row.clear();
    }
    Ok(())
}

fn rsync<'a>(
    source: &File,
    data: &File,
    paths: impl Iterator<Item = &'a Path> + Send,
    options: &[&str],
    meter: Option<&mut Meter<'_>>,
) -> Result<()> {
    let mut command = Command::new("rsync");
    if meter.is_some() {
        command
            .args([
                "--info=progress2,name0,flist0",
                "--no-human-readable",
                "--outbuf=N",
            ])
            .stdout(Stdio::piped());
    }
    // The receiver operates in the pinned destination. The sender can reopen
    // the parent's still-live source fd even when rsync closes inherited fds.
    let mut child = command
        .current_dir(fd_path(data))
        .args([
            "-aHAX",
            "--numeric-ids",
            "--modify-window=-1",
            "--one-file-system",
            // A source hard link must become two independently editable paths.
            "--no-hard-links",
            "--no-devices",
            "--no-specials",
            "--no-recursive",
            "--dirs",
            "--files-from=-",
            "--from0",
        ])
        .args(options)
        .arg("--")
        .arg(format!(
            "/proc/{}/fd/{}/",
            process::id(),
            source.as_raw_fd()
        ))
        .arg(".")
        .stdin(Stdio::piped())
        .spawn()
        .context("start rsync")?;
    let stdin = child.stdin.take().unwrap();
    let write_list = move || -> std::io::Result<()> {
        let mut input = BufWriter::new(stdin);
        for path in paths {
            // Prefix even '#' and ';' filenames so they cannot become comments.
            input.write_all(b"./")?;
            input.write_all(path.as_os_str().as_encoded_bytes())?;
            input.write_all(b"\0")?;
        }
        input.flush()
    };
    let exchange = if let Some(meter) = meter {
        // Drain progress concurrently so neither pipe can stall the other.
        let output = child.stdout.take().unwrap();
        std::thread::scope(|scope| {
            let writer = scope.spawn(write_list);
            let read = read_progress(output, meter).context("read rsync progress");
            writer
                .join()
                .unwrap()
                .context("send file list to rsync")
                .and(read)
        })
    } else {
        write_list().context("send file list to rsync")
    };
    let status = child.wait()?;
    ensure!(status.success(), "rsync failed: {status}");
    exchange
}

fn identical(mut source: File, mut candidate: &File) -> Result<bool> {
    let mut a = [0; 32 * 1024];
    let mut b = [0; 32 * 1024];
    loop {
        let n = source.read(&mut a)?;
        if n == 0 {
            return Ok(candidate.read(&mut b[..1])? == 0);
        }
        candidate.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            return Ok(false);
        }
    }
}

fn regular(root: &File, path: &Path) -> Result<File> {
    let file = beneath(
        root,
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW,
    )?;
    ensure!(
        file.metadata()?.is_file(),
        "not a regular file: {}",
        path.display()
    );
    Ok(file)
}

fn reflink(destination: &File, source: &File) -> Result<bool> {
    if crate::fault("clone-unsupported").is_err() {
        return Ok(false);
    }
    match ioctl_ficlone(destination, source) {
        Ok(()) => Ok(true),
        Err(e)
            if matches!(
                e.raw_os_error(),
                libc::EOPNOTSUPP | libc::ENOTTY | libc::EXDEV | libc::EINVAL | libc::ENOSYS
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

fn supports_reflink(data: &File) -> Result<bool> {
    // Probe the pinned stage before copying a group's first file. A sparse
    // non-empty range exercises FICLONE without writing any source payload.
    let dir = fd_path(data);
    let source = tempfile::tempfile_in(&dir)?;
    source.set_len(4096)?;
    reflink(&tempfile::tempfile_in(dir)?, &source)
}

fn clone_equal(
    source: &File,
    data: &File,
    path: &Path,
    old: &File,
    candidate: &Path,
) -> Result<bool> {
    let previous = regular(old, candidate)?;
    let current = regular(source, path)?;
    if current.metadata()?.len() != previous.metadata()?.len() || !identical(current, &previous)? {
        return Ok(false);
    }
    let file = beneath(data, path, OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY)?;
    let cloned = reflink(&file, &previous)?;
    if !cloned {
        unlinkat(data, path, AtFlags::empty())?;
    }
    Ok(cloned)
}

struct Group<'a> {
    first: &'a Path,
    repeated: bool,
    candidate: Option<(&'a Path, &'a Path)>,
}

fn check_space(data: &File, bytes: u64) -> Result<()> {
    ensure!(
        crate::archive::space(&fd_path(data), bytes)?.can_write(),
        "insufficient space for {bytes} bytes"
    );
    Ok(())
}

pub fn transfer(source: &Path, data: &Path, entries: &Entries, history: &[Snapshot]) -> Result<()> {
    transfer_with_progress(source, data, entries, history, None)
}

pub(crate) fn transfer_with_progress(
    source: &Path,
    data: &Path,
    entries: &Entries,
    history: &[Snapshot],
    mut report: Option<&mut dyn FnMut(Progress)>,
) -> Result<()> {
    let mut meter = if let Some(r) = report.as_mut() {
        let bytes = entries
            .values()
            .filter(|e| e.kind == Kind::File)
            .try_fold(0u64, |n, e| n.checked_add(e.size))
            .context("logical file size overflow")?;
        Some(Meter::start(*r, Phase::Copying, Some(bytes)))
    } else {
        None
    };
    let source = archive_directory(source)?;
    let data = archive_directory(data)?;
    ensure!(
        fs::read_dir(fd_path(&data))?.next().transpose()?.is_none(),
        "archive stage is not empty"
    );
    let mut groups = HashMap::new();
    for (path, entry) in entries {
        check_relative(path)?;
        let meta = beneath(&source, path, OFlags::PATH | OFlags::NOFOLLOW)?.metadata()?;
        let valid = match entry.kind {
            Kind::Directory => meta.is_dir(),
            Kind::Symlink => meta.is_symlink(),
            Kind::File => meta.is_file() && meta.len() == entry.size,
        };
        ensure!(valid, "source changed: {}", path.display());
        if entry.kind == Kind::File && entry.size > 0 {
            groups
                .entry((entry.size, &entry.digest))
                .and_modify(|group: &mut Group<'_>| group.repeated = true)
                .or_insert(Group {
                    first: path,
                    repeated: false,
                    candidate: None,
                });
        }
    }
    for snapshot in history.iter().rev() {
        for (path, entry) in &snapshot.manifest.entries {
            if entry.kind == Kind::File
                && let Some(group) = groups.get_mut(&(entry.size, &entry.digest))
            {
                group.candidate.get_or_insert((&snapshot.path, path));
            }
        }
    }
    let clone_repeated = groups.values().any(|g| g.repeated) && supports_reflink(&data)?;
    // Keep parents writable until all copies exist. The final rsync applies
    // directory metadata, ACLs and xattrs, including on pre-cloned files.
    if clone_repeated || groups.values().any(|g| g.candidate.is_some()) {
        for (path, entry) in entries {
            if entry.kind == Kind::Directory {
                mkdirat(&data, path, Mode::RWXU)?;
            }
        }
    }
    let mut first_batch = Vec::new();
    let mut first_bytes = 0_u64;
    let mut initial = 0_u64;
    // Keep the caller's per-entry metadata allowance in the total budget,
    // including when a failed clone requires an independent copy.
    let mut remaining = (entries.len() as u64).saturating_mul(4096);
    for (&(size, _), group) in &groups {
        if let Some((snapshot, candidate)) = group.candidate {
            let old = archive_directory(&snapshot.join("data"))?;
            if clone_equal(&source, &data, group.first, &old, candidate)? {
                if let Some(meter) = &mut meter {
                    meter.advance(size);
                }
                continue;
            }
        }
        let reserved = size
            .checked_next_multiple_of(4096)
            .context("file too large")?;
        if clone_repeated && group.repeated {
            first_batch.push(group.first);
            first_bytes = first_bytes.saturating_add(size);
            initial = initial.saturating_add(reserved);
        } else {
            remaining = remaining.saturating_add(reserved);
        }
    }
    if !first_batch.is_empty() {
        check_space(&data, initial.saturating_add(remaining))?;
        rsync(
            &source,
            &data,
            first_batch.into_iter(),
            &["--no-implied-dirs"],
            meter.as_mut(),
        )?;
        if let Some(meter) = &mut meter {
            meter.advance(first_bytes);
        }
    }
    for (path, entry) in entries {
        if entry.kind != Kind::File || entry.size == 0 {
            continue;
        }
        let first = groups[&(entry.size, &entry.digest)].first;
        // Without reflinks there is only one rsync batch. Charge every path
        // up front. Even a successful probe cannot guarantee each real clone.
        if first == path {
            continue;
        }
        if clone_repeated && clone_equal(&source, &data, path, &data, first)? {
            if let Some(meter) = &mut meter {
                meter.advance(entry.size);
            }
        } else {
            let size = entry
                .size
                .checked_next_multiple_of(4096)
                .context("file too large")?;
            remaining = remaining.saturating_add(size);
        }
    }
    check_space(&data, remaining)?;
    // Only byte-checked clones and initial rsync copies can already exist in
    // this private, initially empty stage. Always verify the complete result.
    rsync(
        &source,
        &data,
        entries.keys().map(PathBuf::as_path),
        &["--size-only"],
        meter.as_mut(),
    )?;
    if let Some(meter) = meter {
        meter.finish();
    }
    verify_tree(&data, entries, report)
}

pub fn restore(data: &Path, entries: &Entries, relative: &Path, destination: &Path) -> Result<()> {
    check_relative(relative)?;
    let entry = entries.get(relative).context("file absent from manifest")?;
    ensure!(
        entry.kind != Kind::Directory,
        "restore requires a file or symlink"
    );
    let name = destination
        .file_name()
        .context("missing destination filename")?;
    ensure!(
        destination
            .as_os_str()
            .as_encoded_bytes()
            .ends_with(name.as_encoded_bytes()),
        "destination must name a file"
    );
    let parent = destination.parent().context("missing destination parent")?;
    let parent = directory(if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    })?;
    let dest = fd_path(&parent).join(name);
    match fs::symlink_metadata(&dest) {
        Ok(_) => bail!("destination already exists: {}", destination.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let source = archive_directory(data)?;
    verify_entry(&source, relative, entry)?;
    let sandbox = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(fd_path(&parent))?;
    let stage = archive_directory(sandbox.path())?;
    rsync(
        &source,
        &stage,
        std::iter::once(relative),
        &["--no-relative"],
        None,
    )?;
    let leaf = Path::new(relative.file_name().unwrap());
    verify_entry(&stage, leaf, entry)?;
    if entry.kind == Kind::File {
        regular(&stage, leaf)?.sync_all()?;
    }
    // Check atomically again: another writer may have won during the copy.
    renameat_with(&stage, leaf, &parent, name, RenameFlags::NOREPLACE)
        .with_context(|| format!("publish restore {}", destination.display()))?;
    stage.sync_all()?;
    parent.sync_all()?;
    Ok(())
}
