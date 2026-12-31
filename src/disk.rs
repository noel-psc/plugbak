mod scrub;

use crate::{check_name, check_relative, progress::Progress};
use anyhow::{Context, Result, ensure};
use rustix::fs::{
    AtFlags, CWD, FlockOperation, Mode, OFlags, ResolveFlags, Statx, StatxAttributes, StatxFlags,
    flock, openat2, statx, syncfs,
};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::Arc;

const MARKER: &str = ".plugbak-id";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Target {
    Directory {
        path: PathBuf,
        id: String,
    },
    Btrfs {
        path: PathBuf,
        uuid: String,
        id: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Inspect,
    Enroll,
    Write,
}

pub fn validate_uuid(uuid: &str) -> Result<()> {
    ensure!(
        uuid.len() == 36
            && uuid.bytes().enumerate().all(|(index, b)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
                }
            }),
        "expected a canonical lowercase Btrfs UUID"
    );
    Ok(())
}

impl Target {
    pub fn path(&self) -> &Path {
        match self {
            Self::Directory { path, .. } | Self::Btrfs { path, .. } => path,
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Directory { id, .. } | Self::Btrfs { id, .. } => id,
        }
    }

    pub fn validate(&self) -> Result<()> {
        check_name(self.id())?;
        let relative = self
            .path()
            .to_str()
            .and_then(|s| s.strip_prefix('/'))
            .context("expected an absolute target path")?;
        check_relative(Path::new(relative))?;
        if let Self::Btrfs { uuid, .. } = self {
            validate_uuid(uuid)?;
        }
        Ok(())
    }

    /// A report may borrow an existing mount; it must never attach a device,
    /// initialize a marker, trigger health checks, or flush the target.
    pub fn inspect<T>(&self, op: impl FnOnce(&Volume) -> Result<T>) -> Result<T> {
        self.validate()?;
        let dir = open_dir(self.path())?;
        if matches!(self, Self::Btrfs { .. }) {
            ensure!(
                mount_root(&identity(&dir)?)?,
                "target must already be mounted for analysis"
            );
        }
        self.with_volume(dir, Access::Inspect, false, op)
    }

    pub fn mounted<T>(
        &self,
        enroll: bool,
        op: impl FnOnce(&Volume) -> Result<T>,
    ) -> Result<Option<T>> {
        self.validate()?;
        let access = if enroll {
            Access::Enroll
        } else {
            Access::Write
        };
        let dir = open_dir(self.path())?;
        if let Self::Btrfs { uuid, .. } = self {
            if mount_root(&identity(&dir)?)? {
                self.check_pin(&dir)?;
                eprintln!(
                    "Borrowing the existing Btrfs mount for {}. It will remain mounted.",
                    self.id()
                );
            } else {
                let Some(node) = device_for(uuid)? else {
                    return Ok(None);
                };
                return private_mount(&dir, self.path(), &node, uuid, |mounted| {
                    self.with_volume(mounted, access, true, op)
                })
                .map(Some);
            }
        }
        self.with_volume(dir, access, false, op).map(Some)
    }

    /// Recheck the supervisor's inherited descriptor in a worker after dropping privileges.
    pub fn check_root(&self, root: &Path) -> Result<()> {
        self.validate()?;
        ensure!(
            root.to_str()
                .and_then(|s| s.strip_prefix("/proc/self/fd/"))
                .is_some_and(|s| s.parse::<u32>().is_ok()),
            "expected an inherited volume descriptor"
        );
        let dir = File::from(openat2(
            CWD,
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::empty(),
        )?);
        self.check_pin(&dir)?;
        check_marker(&dir, self.id())
    }

    fn check_pin(&self, dir: &File) -> Result<Option<PathBuf>> {
        let pin = identity(dir)?;
        let current = identity(&open_dir(self.path())?)?;
        ensure!(
            pin.stx_mnt_id == current.stx_mnt_id
                && pin.stx_ino == current.stx_ino
                && pin.stx_dev_major == current.stx_dev_major
                && pin.stx_dev_minor == current.stx_dev_minor,
            "target directory or mount was replaced"
        );
        match self {
            Self::Btrfs { uuid, .. } => verify_btrfs(dir, &pin, uuid).map(Some),
            Self::Directory { .. } => Ok(None),
        }
    }

    fn with_volume<T>(
        &self,
        dir: File,
        access: Access,
        private_mount: bool,
        op: impl FnOnce(&Volume) -> Result<T>,
    ) -> Result<T> {
        // Lock the directory itself. A path-based lock could be bypassed by a rename or a bind mount.
        let lock = if access == Access::Inspect {
            FlockOperation::NonBlockingLockShared
        } else {
            FlockOperation::NonBlockingLockExclusive
        };
        flock(&dir, lock).context("target is busy or cannot be locked")?;
        let volume = Volume {
            target: self,
            private_mount,
            root: fd_path(&dir),
            dir: Arc::new(dir),
            delegated: std::cell::Cell::new(false),
        };
        if access == Access::Enroll {
            self.check_pin(&volume.dir)?;
            volume.enroll()?;
        }
        volume.check()?;
        let result = op(&volume);
        if access != Access::Inspect && matches!(self, Self::Btrfs { .. }) {
            syncfs(&*volume.dir).context("failed to sync Btrfs target")?;
        }
        let value = result?;
        volume.check()?;
        Ok(value)
    }
}

pub struct Volume<'a> {
    target: &'a Target,
    private_mount: bool,
    dir: Arc<File>,
    root: PathBuf,
    delegated: std::cell::Cell<bool>,
}

impl Drop for Volume<'_> {
    fn drop(&mut self) {
        // CLOEXEC takes effect only at exec, not fork. End non-delegated
        // leases here even if another thread has just spawned an unrelated child.
        if !self.delegated.get() {
            let _ = flock(&*self.dir, FlockOperation::Unlock);
        }
    }
}

impl Volume<'_> {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn owns_mount(&self) -> bool {
        self.private_mount
    }

    /// Pass the pinned directory and its lock only to this command. The command
    /// itself holds the lease too, so spawning it later cannot expose a reused fd.
    pub fn inherit(&self, command: &mut Command) -> Result<()> {
        self.check()?;
        self.pass_lease(command);
        Ok(())
    }

    fn pass_lease(&self, command: &mut Command) {
        self.delegated.set(true);
        let dir = Arc::clone(&self.dir);
        // SAFETY: after fork we use only fcntl and errno, both async-signal-safe.
        unsafe {
            command.pre_exec(move || syscall(libc::fcntl(dir.as_raw_fd(), libc::F_SETFD, 0)));
        }
    }

    pub fn health(&self) -> Result<()> {
        self.probe_health(None, || self.checked_device())
    }

    pub fn scrub(&self, report: &mut (dyn FnMut(Progress) + Send)) -> Result<()> {
        self.probe_health(Some(report), || self.checked_device())
    }

    fn probe_health(
        &self,
        scrub: Option<&mut (dyn FnMut(Progress) + Send)>,
        check: impl Fn() -> Result<Option<PathBuf>>,
    ) -> Result<()> {
        let Some(device) = check()? else {
            return Ok(());
        };
        let disk = whole_disk(&device)?;
        let output = system_tool("smartctl")
            .args(["--json=o", "-i", "-H"])
            .arg(disk)
            .output()
            .context("SMART health unknown (cannot run smartctl)")?;
        let status = output
            .status
            .code()
            .context("SMART health unknown (smartctl interrupted)")?;
        check_smart(status, &output.stdout)?;
        let recheck = || -> Result<()> {
            ensure!(
                check()?.as_ref() == Some(&device),
                "Btrfs device changed during health check"
            );
            Ok(())
        };
        let stats = || {
            recheck()?;
            self.btrfs(&["device", "stats", "--check"], check_device_stats)?;
            recheck()
        };
        stats()?;
        if let Some(report) = scrub {
            scrub::observe(&self.dir, report, || {
                self.btrfs(&["scrub", "start", "-B", "-r", "-R", "-d"], check_scrub)
            })?;
            stats()?;
        }
        Ok(())
    }

    fn btrfs(&self, args: &[&str], verify: fn(&str) -> Result<()>) -> Result<()> {
        let mut command = system_tool("btrfs");
        // probe_health has checked the pin and, except on first enrollment, the marker.
        self.pass_lease(&mut command);
        let output = command
            .args(args)
            .arg(&self.root)
            .output()
            .with_context(|| format!("cannot run btrfs {}", args[0]))?;
        ensure!(
            output.status.success(),
            "btrfs {} failed ({})",
            args[0],
            output.status
        );
        verify(std::str::from_utf8(&output.stdout).context("unreadable Btrfs health report")?)
    }

    fn enroll(&self) -> Result<()> {
        let destination = self.root.join(MARKER);
        match fs::symlink_metadata(&destination) {
            Ok(_) => return self.health(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        // Only a new marker can use the pin alone. Even creating the temporary
        // file must wait for SMART and device stats on the verified mount.
        self.probe_health(None, || self.target.check_pin(&self.dir))?;
        let mut marker = tempfile::NamedTempFile::new_in(&self.root)?;
        writeln!(marker, "{}", self.target.id())?;
        marker
            .as_file()
            .set_permissions(Permissions::from_mode(0o644))?;
        marker.as_file().sync_all()?;
        marker.persist_noclobber(destination)?;
        self.dir.sync_all()?;
        Ok(())
    }

    pub fn check(&self) -> Result<()> {
        self.checked_device().map(|_| ())
    }

    fn checked_device(&self) -> Result<Option<PathBuf>> {
        let device = self.target.check_pin(&self.dir)?;
        check_marker(&self.dir, self.target.id())?;
        Ok(device)
    }
}

fn identity(dir: &File) -> Result<Statx> {
    let fields = StatxFlags::MNT_ID | StatxFlags::INO;
    let info = statx(dir, "", AtFlags::EMPTY_PATH, fields)?;
    ensure!(
        info.stx_mask & fields.bits() == fields.bits(),
        "missing mount or inode identity"
    );
    Ok(info)
}

fn open_dir(path: &Path) -> Result<File> {
    let fd = openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .context("target must be an existing directory without symlink components")?;
    Ok(File::from(fd))
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn mount_root(info: &Statx) -> Result<bool> {
    ensure!(
        info.stx_attributes_mask
            .contains(StatxAttributes::MOUNT_ROOT),
        "cannot identify mount roots"
    );
    Ok(info.stx_attributes.contains(StatxAttributes::MOUNT_ROOT))
}

fn device_for(uuid: &str) -> Result<Option<PathBuf>> {
    let name = Path::new("/dev/disk/by-uuid").join(uuid);
    let device = match name.canonicalize() {
        Ok(device) => device,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        device.starts_with("/dev") && device.metadata()?.file_type().is_block_device(),
        "expected a block device for the configured Btrfs UUID"
    );
    Ok(Some(device))
}

fn matches_uuid(bytes: &[u8], uuid: &str) -> bool {
    const HEX: &[u8] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|&b| [HEX[(b >> 4) as usize], HEX[(b & 15) as usize]])
        .eq(uuid.bytes().filter(|&b| b != b'-'))
}

fn verify_superblock(device: &File, uuid: &str) -> Result<()> {
    // Linux uapi/linux/btrfs_tree.h, packed btrfs_super_block. Refuse a stale udev
    // link before even asking the kernel to mount (which can replay the tree log).
    let mut header = [0u8; 144];
    device.read_exact_at(&mut header, 64 * 1024)?;
    ensure!(
        &header[64..72] == b"_BHRfS_M"
            && matches_uuid(&header[32..48], uuid)
            && header[136..144] == 1_u64.to_le_bytes(),
        "expected a single-device Btrfs superblock with the configured UUID"
    );
    Ok(())
}

fn syscall(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) struct BtrfsIdentity {
    pub members: u64,
    max_id: u64,
    fsid: [u8; 16],
}

impl BtrfsIdentity {
    pub(crate) fn allocation_root(&self) -> Result<PathBuf> {
        use std::fmt::Write as _;
        let mut uuid = String::with_capacity(36);
        for (i, b) in self.fsid.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                uuid.push('-');
            }
            write!(&mut uuid, "{b:02x}")?;
        }
        Ok(Path::new("/sys/fs/btrfs").join(uuid).join("allocation"))
    }
}

pub(crate) fn btrfs_identity(dir: &File) -> Result<BtrfsIdentity> {
    let mut fs = [0u8; 1024];
    // SAFETY: BTRFS_IOC_FS_INFO fills exactly this size of writable buffer.
    unsafe {
        syscall(libc::ioctl(
            dir.as_raw_fd(),
            libc::_IOR::<[u8; 1024]>(0x94, 31),
            fs.as_mut_ptr(),
        ))
        .context("cannot identify mounted Btrfs filesystem")?;
    }
    Ok(BtrfsIdentity {
        max_id: u64::from_ne_bytes(fs[..8].try_into()?),
        members: u64::from_ne_bytes(fs[8..16].try_into()?),
        fsid: fs[16..32].try_into()?,
    })
}

fn verify_btrfs(dir: &File, info: &Statx, uuid: &str) -> Result<PathBuf> {
    ensure!(
        mount_root(info)? && info.stx_ino == 256,
        "target is not a Btrfs root mount"
    );
    let fs = btrfs_identity(dir)?;
    let mut subvol = [0u8; 504];
    // SAFETY: BTRFS_IOC_GET_SUBVOL_INFO fills the initialized 504-byte buffer.
    unsafe {
        syscall(libc::ioctl(
            dir.as_raw_fd(),
            libc::_IOR::<[u8; 504]>(0x94, 60),
            subvol.as_mut_ptr(),
        ))
        .context("cannot identify mounted Btrfs subvolume")?;
    }
    ensure!(
        fs.members == 1 && matches_uuid(&fs.fsid, uuid) && subvol[..8] == 5_u64.to_ne_bytes(),
        "expected the configured single-device Btrfs top-level mount"
    );
    let device = device_for(uuid)?.context("mounted device disappeared")?;
    let mut devices = fs::read_dir(format!("/sys/fs/btrfs/{uuid}/devices"))?;
    let actual = devices.next().context("missing Btrfs member")??.path();
    ensure!(
        devices.next().is_none()
            && block_number(&device)? == fs::read_to_string(actual.join("dev"))?.trim(),
        "mounted Btrfs device differs from the configured physical device"
    );
    Ok(device)
}

fn block_number(path: &Path) -> Result<String> {
    let metadata = path.metadata()?;
    ensure!(
        metadata.file_type().is_block_device(),
        "expected a block device"
    );
    let dev = metadata.rdev();
    Ok(format!("{}:{}", libc::major(dev), libc::minor(dev)))
}

// The kernel tears down our private mount namespace on last exit, including
// abrupt termination. Never send umount to a path that may have been replaced.
struct Namespace {
    original: Option<File>,
    cwd: File,
}

impl Namespace {
    fn enter() -> Result<Self> {
        let original = File::open("/proc/thread-self/ns/mnt")?;
        let cwd = File::open(".")?;
        // SAFETY: unshare and the mount-propagation operation take only constant
        // flags, null optional pointers, and a static NUL-terminated path.
        unsafe {
            syscall(libc::unshare(libc::CLONE_NEWNS))
                .context("cannot create a private mount namespace")?;
            let namespace = Self {
                original: Some(original),
                cwd,
            };
            syscall(libc::mount(
                ptr::null(),
                c"/".as_ptr(),
                ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                ptr::null(),
            ))
            .context("cannot isolate private mounts")?;
            Ok(namespace)
        }
    }

    fn leave(&mut self) -> Result<()> {
        if let Some(original) = self.original.take() {
            // SAFETY: the saved descriptor refers to this thread's initial mount namespace.
            syscall(unsafe { libc::setns(original.as_raw_fd(), libc::CLONE_NEWNS) })
                .context("failed to leave private mount namespace")?;
            rustix::process::fchdir(&self.cwd)?;
        }
        Ok(())
    }
}

impl Drop for Namespace {
    fn drop(&mut self) {
        if let Err(error) = self.leave() {
            eprintln!("{error:#}");
        }
    }
}

fn private_mount<T>(
    original: &File,
    path: &Path,
    node: &Path,
    uuid: &str,
    op: impl FnOnce(File) -> Result<T>,
) -> Result<T> {
    let mut namespace = Namespace::enter()?;
    let result = (|| {
        // Open again in this namespace. The old fd still refers to the host's mount tree.
        let point = open_dir(path)?;
        let old = original.metadata()?;
        let new = point.metadata()?;
        ensure!(
            (old.dev(), old.ino()) == (new.dev(), new.ino()) && !mount_root(&identity(&point)?)?,
            "mount point changed while acquiring target"
        );
        ensure!(
            fs::read_dir(fd_path(&point))?.next().is_none(),
            "refusing to hide files at mount point"
        );
        let device = File::open(node)?;
        verify_superblock(&device, uuid)?;
        let source = CString::new(fd_path(&device).as_os_str().as_encoded_bytes())?;
        let node = CString::new(node.as_os_str().as_encoded_bytes())?;
        let destination = CString::new(fd_path(&point).as_os_str().as_encoded_bytes())?;
        // Btrfs records the source name for other processes, so give it the real /dev
        // path. Pin the already verified node there in the private namespace first.
        // SAFETY: the C strings and their file descriptors remain live for both mounts.
        unsafe {
            syscall(libc::mount(
                source.as_ptr(),
                node.as_ptr(),
                ptr::null(),
                libc::MS_BIND,
                ptr::null(),
            ))
            .context("cannot pin the Btrfs device node")?;
            syscall(libc::mount(
                node.as_ptr(),
                destination.as_ptr(),
                c"btrfs".as_ptr(),
                libc::MS_NODEV | libc::MS_NOEXEC | libc::MS_NOSUID,
                c"subvolid=5".as_ptr().cast(),
            ))
            .context("private Btrfs mount failed")?;
        }
        op(open_dir(path)?)
    })();
    namespace.leave()?;
    result
}

fn system_tool(tool: &str) -> Command {
    let mut command = Command::new(tool);
    command
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
    command
}

// A partition's sysfs parent is its whole disk. Do not strip digits from
// names such as nvme0n1, or require a parent for a whole-disk filesystem.
fn whole_disk(device: &Path) -> Result<PathBuf> {
    let mut sys = Path::new("/sys/dev/block")
        .join(block_number(device)?)
        .canonicalize()?;
    if sys.join("partition").try_exists()? {
        sys.pop();
    }
    let disk = Path::new("/dev").join(sys.file_name().context("missing disk name")?);
    ensure!(
        block_number(&disk)? == fs::read_to_string(sys.join("dev"))?.trim(),
        "whole-disk device changed"
    );
    Ok(disk)
}

/// Evaluate `smartctl --json=o -i -H`. Unsupported hardware is not a pass.
pub fn check_smart(exit_code: i32, report: &[u8]) -> Result<()> {
    ensure!(
        (0..=255).contains(&exit_code),
        "SMART health unknown (invalid exit status)"
    );
    ensure!(
        exit_code & 0xf8 == 0,
        "SMART health check failed (status {exit_code})"
    );
    let report: serde_json::Value =
        serde_json::from_slice(report).context("SMART health unknown (invalid report)")?;
    let passed = report["smart_status"]["passed"].as_bool();
    ensure!(passed != Some(false), "SMART health check failed");
    let smartctl = &report["smartctl"];
    let bridge = ["output", "messages"].iter().any(|&key| {
        smartctl[key].as_array().is_some_and(|lines| {
            lines.iter().any(|line| {
                line.as_str()
                    .or_else(|| line["string"].as_str())
                    .is_some_and(|text| text.contains("Unknown USB bridge"))
            })
        })
    });
    ensure!(
        !bridge && report["smart_support"]["available"] != false,
        "SMART unsupported by this device or USB bridge"
    );
    ensure!(
        exit_code == 0
            && smartctl["exit_status"] == 0
            && passed == Some(true)
            && report["smart_support"]["enabled"] != false,
        "SMART health unknown (status {exit_code}, incomplete or inconsistent report)"
    );
    Ok(())
}

fn record_zero(required: &mut [&str], key: &str, value: &str) -> Result<()> {
    let entry = required
        .iter_mut()
        .find(|name| **name == key)
        .with_context(|| format!("unknown or duplicate Btrfs counter {key}"))?;
    let count = value
        .trim()
        .parse::<u64>()
        .with_context(|| format!("missing or invalid Btrfs counter {key}"))?;
    ensure!(count == 0, "Btrfs reported {count} {key}");
    *entry = "";
    Ok(())
}

/// Evaluate `btrfs device stats --check` even when the command exited successfully.
pub fn check_device_stats(report: &str) -> Result<()> {
    let mut required = [
        "write_io_errs",
        "read_io_errs",
        "flush_io_errs",
        "corruption_errs",
        "generation_errs",
    ];
    let mut member = None;
    for line in report.lines().map(str::trim).filter(|s| !s.is_empty()) {
        let (device, field) = line
            .strip_prefix('[')
            .and_then(|s| s.split_once("]."))
            .context("invalid Btrfs device statistics")?;
        ensure!(
            device.starts_with('/') && *member.get_or_insert(device) == device,
            "expected one present Btrfs device"
        );
        let (key, value) = field
            .split_once(char::is_whitespace)
            .context("missing Btrfs statistic")?;
        record_zero(&mut required, key, value)?;
    }
    ensure!(
        required.iter().all(|key| key.is_empty()),
        "incomplete Btrfs device statistics"
    );
    Ok(())
}

/// `scrub start -B -r -R -d` includes corrected and unverified errors omitted
/// from exit status or the human-readable aggregate.
pub fn check_scrub(report: &str) -> Result<()> {
    let mut required = [
        "read_errors",
        "csum_errors",
        "verify_errors",
        "super_errors",
        "malloc_errors",
        "uncorrectable_errors",
        "unverified_errors",
        "corrected_errors",
    ];
    let mut device = false;
    let mut finished = false;
    for line in report.lines().map(str::trim) {
        if let Some(header) = line.strip_prefix("Scrub device ") {
            ensure!(
                !device
                    && header.starts_with('/')
                    && header.contains(" (id ")
                    && header.ends_with(") done"),
                "expected one completed Btrfs device scrub"
            );
            device = true;
        } else if let Some((key, value)) = line.split_once(':') {
            if key == "Status" {
                ensure!(
                    device && !finished && value.trim() == "finished",
                    "Btrfs scrub did not finish"
                );
                finished = true;
            } else if key.ends_with("_errors") {
                ensure!(device, "missing scrub device");
                record_zero(&mut required, key, value)?;
            }
        }
    }
    ensure!(
        finished && required.iter().all(|key| key.is_empty()),
        "incomplete Btrfs scrub report"
    );
    Ok(())
}

fn check_marker(dir: &File, id: &str) -> Result<()> {
    // Inspect with O_PATH before opening for I/O: even a device or FIFO is harmless.
    let marker = File::from(
        openat2(
            dir,
            MARKER,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )
        .context("volume marker missing or inaccessible")?,
    );
    let metadata = marker.metadata()?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1 && metadata.dev() == dir.metadata()?.dev(),
        "expected a regular volume marker without additional links on the target"
    );
    let mut bytes = [0; 81]; // check_name limits IDs to 80 ASCII bytes
    let mut reader = File::open(fd_path(&marker))?;
    reader
        .read_exact(&mut bytes[..=id.len()])
        .context("truncated volume marker")?;
    ensure!(
        &bytes[..id.len()] == id.as_bytes()
            && bytes[id.len()] == b'\n'
            && reader.read(&mut bytes[..1])? == 0,
        "volume marker does not match configured target ID"
    );
    Ok(())
}
