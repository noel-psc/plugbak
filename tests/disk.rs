use anyhow::Result;
use plugbak::disk::{Target, Volume, check_device_stats, check_scrub, check_smart};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Stdio};

fn directory(path: &Path, id: &str) -> Target {
    Target::Directory {
        path: path.to_owned(),
        id: id.to_owned(),
    }
}

#[test]
fn s01_only_explicit_enrollment_creates_a_marker_and_never_replaces_a_conflict() -> Result<()> {
    let root = tempfile::tempdir()?;
    let target = directory(root.path(), "test-disk");
    let marker = root.path().join(".plugbak-id");
    let write = |volume: &Volume| -> Result<()> {
        fs::write(volume.root().join("sentinel"), "changed")?;
        Ok(())
    };
    assert!(target.mounted(false, write).is_err());
    assert!(fs::read_dir(root.path())?.next().is_none());
    target.mounted(true, |volume| volume.check())?;
    assert_eq!(fs::read_to_string(&marker)?, "test-disk\n");
    let enrolled = fs::metadata(&marker)?;
    assert_eq!(enrolled.permissions().mode() & 0o777, 0o644);
    target.mounted(true, |volume| volume.health())?;
    assert_eq!(fs::metadata(&marker)?.ino(), enrolled.ino());
    let other = directory(root.path(), "wrong");
    assert!(other.mounted(true, write).is_err());
    assert!(other.mounted(false, write).is_err());
    assert!(!root.path().join("sentinel").exists());
    target.mounted(false, write)?;
    assert_eq!(fs::read_to_string(root.path().join("sentinel"))?, "changed");
    Ok(())
}

#[test]
fn s01_rejects_missing_paths_and_markers_linked_from_outside() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("disk");
    let target = directory(&path, "test-disk");
    let marker = path.join(".plugbak-id");
    let outside = root.path().join("outside");
    fs::write(&outside, "test-disk\n")?;
    let enter = |_: &Volume| -> Result<()> { panic!("unverified target was accepted") };
    assert!(target.mounted(true, enter).is_err());
    assert!(!path.exists());
    fs::create_dir(&path)?;
    let link = root.path().join("link");
    symlink(&path, &link)?;
    assert!(directory(&link, "test-disk").mounted(true, enter).is_err());
    symlink(&outside, &marker)?;
    assert!(target.mounted(true, enter).is_err());
    assert!(marker.is_symlink());
    fs::remove_file(&marker)?;
    fs::hard_link(&outside, &marker)?;
    assert!(target.mounted(false, enter).is_err());
    assert_eq!(fs::read_to_string(outside)?, "test-disk\n");
    Ok(())
}

#[test]
fn s07_same_marker_on_a_replacement_cannot_redirect_io_or_complete_an_operation() -> Result<()> {
    let base = tempfile::tempdir()?;
    let path = base.path().join("mount");
    let old = base.path().join("original");
    fs::create_dir(&path)?;
    let target = directory(&path, "test-disk");
    let result = target.mounted(true, |volume| {
        target.check_root(volume.root())?;
        fs::rename(&path, &old)?;
        fs::create_dir(&path)?;
        fs::copy(old.join(".plugbak-id"), path.join(".plugbak-id"))?;
        fs::write(path.join("sentinel"), "untouched")?;
        fs::write(volume.root().join("sentinel"), "original")?;
        assert!(volume.check().is_err());
        assert!(target.check_root(volume.root()).is_err());
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(fs::read_to_string(path.join("sentinel"))?, "untouched");
    assert_eq!(fs::read_to_string(old.join("sentinel"))?, "original");
    Ok(())
}

#[test]
#[ignore = "requires unprivileged user and mount namespaces"]
fn s07_bind_mount_with_identical_inode_still_invalidates_the_lease() -> Result<()> {
    const CHILD: &str = "PLUGBAK_DISK_TEST_NAMESPACE";
    if std::env::var_os(CHILD).is_none() {
        let work = tempfile::tempdir()?;
        let status = Command::new("unshare")
            .args([
                "--user",
                "--map-current-user",
                "--keep-caps",
                "--mount",
                "--propagation",
                "private",
            ])
            .arg(std::env::current_exe()?)
            .args([
                "--ignored",
                "--exact",
                "s07_bind_mount_with_identical_inode_still_invalidates_the_lease",
            ])
            .env(CHILD, "1")
            .current_dir(work.path())
            .status()?;
        assert!(status.success());
        assert_eq!(
            fs::read_to_string(work.path().join("completed"))?,
            "checked"
        );
        return Ok(());
    }

    // Never trust an environment variable for isolation. Make the calling thread's
    // mount tree private before any bind, even when launched outside the harness.
    // SAFETY: no data argument and all path arguments are static C strings.
    unsafe {
        assert_eq!(libc::unshare(libc::CLONE_NEWNS), 0);
        assert_eq!(
            libc::mount(
                std::ptr::null(),
                c"/".as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null()
            ),
            0
        );
    }
    let path = std::env::current_dir()?.join("disk");
    fs::create_dir(&path)?;
    let target = directory(&path, "disk");
    let result = target.mounted(true, |volume| {
        // SAFETY: both names refer to the same temporary directory, isolated above.
        unsafe {
            assert_eq!(
                libc::mount(
                    c"disk".as_ptr(),
                    c"disk".as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND,
                    std::ptr::null()
                ),
                0
            );
        }
        let pinned = volume.root().metadata()?;
        let replacement = path.metadata()?;
        assert_eq!(
            (pinned.dev(), pinned.ino()),
            (replacement.dev(), replacement.ino())
        );
        assert!(volume.check().is_err());
        fs::write("completed", "checked")?;
        Ok(())
    });
    assert!(result.is_err());
    Ok(())
}

#[test]
fn s01_marker_is_checked_again_before_returning_success() -> Result<()> {
    let root = tempfile::tempdir()?;
    let target = directory(root.path(), "test-disk");
    let result = target.mounted(true, |volume| {
        fs::write(volume.root().join(".plugbak-id"), "test-disk\nextra")?;
        assert!(volume.check().is_err());
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(
        fs::read_to_string(root.path().join(".plugbak-id"))?,
        "test-disk\nextra"
    );
    Ok(())
}

#[test]
fn s08_renaming_a_busy_disk_cannot_bypass_its_lock_or_block_a_different_disk() -> Result<()> {
    let root = tempfile::tempdir()?;
    let first = root.path().join("first");
    let moved = root.path().join("moved");
    let second = root.path().join("second");
    fs::create_dir(&first)?;
    fs::create_dir(&second)?;
    let busy = directory(&first, "disk");
    let independent = directory(&second, "disk");
    busy.mounted(true, |_| {
        fs::rename(&first, &moved)?;
        let same = directory(&moved, "disk");
        let other = same.mounted(false, |volume| {
            fs::write(volume.root().join("lost-race"), "bad")?;
            Ok(())
        });
        assert!(other.is_err());
        assert!(!moved.join("lost-race").exists());
        independent.mounted(true, |volume| {
            fs::write(volume.root().join("independent"), "ok")?;
            Ok(())
        })?;
        fs::rename(&moved, &first)?;
        Ok(())
    })?;
    assert_eq!(fs::read_to_string(second.join("independent"))?, "ok");
    assert_eq!(busy.mounted(false, |_| Ok("released"))?, Some("released"));
    Ok(())
}

#[test]
fn s08_unrelated_fork_does_not_extend_a_finished_lease() -> Result<()> {
    use std::os::{fd::AsRawFd, unix::net::UnixStream};
    let root = tempfile::tempdir()?;
    let target = directory(root.path(), "independent");
    let (mut parent, child) = UnixStream::pair()?;
    let child_fd = child.as_raw_fd();
    let pid = target
        .mounted(true, |_| {
            // Hold an unrelated child between fork and exec while the lease ends.
            // SAFETY: the child uses only read and _exit; no Rust destructors run.
            let pid = unsafe { libc::fork() };
            if pid == 0 {
                let mut buf = [0u8];
                unsafe {
                    libc::read(child_fd, buf.as_mut_ptr().cast(), 1);
                    libc::_exit(0);
                }
            }
            anyhow::ensure!(pid > 0, "fork failed");
            Ok(pid)
        })?
        .unwrap();
    let next = target.mounted(false, |_| Ok("acquired"));
    let sent = parent.write_all(b"x");
    // SAFETY: pid belongs to this test, no status pointer is supplied.
    assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
    sent?;
    assert_eq!(next?, Some("acquired"));
    Ok(())
}

#[test]
fn s08_worker_keeps_the_lease_after_the_supervisor_releases_its_copy() -> Result<()> {
    let root = tempfile::tempdir()?;
    let target = directory(root.path(), "disk");
    let mut worker = target
        .mounted(true, |volume| {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", r#"read -r request && cat "$1/.plugbak-id""#, "worker"])
                .arg(volume.root())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            volume.inherit(&mut command)?;
            Ok(command.spawn()?)
        })?
        .unwrap();
    let competing = target.mounted(false, |_| Ok("entered"));
    let sent = worker.stdin.take().unwrap().write_all(b"go\n");
    let output = worker.wait_with_output()?;
    sent?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"disk\n");
    assert!(competing.is_err());
    assert_eq!(target.mounted(false, |_| Ok("entered"))?, Some("entered"));
    Ok(())
}

#[test]
fn s01_s07_offline_volumes_never_fall_through_to_the_mountpoint() -> Result<()> {
    let root = tempfile::tempdir()?;
    let disk = |path: &Path| Target::Btrfs {
        path: path.to_owned(),
        uuid: "00000000-0000-0000-0000-000000000000".into(),
        id: "offline".into(),
    };
    let enter = |_: &Volume| -> Result<()> { panic!("wrong physical volume") };
    assert_eq!(disk(root.path()).mounted(true, enter)?, None);
    assert!(fs::read_dir(root.path())?.next().is_none());
    // procfs is an existing, unrelated mount. Never acquire or release it.
    assert!(disk(Path::new("/proc")).mounted(false, enter).is_err());
    assert!(Path::new("/proc/self/mountinfo").is_file());
    Ok(())
}

#[test]
fn s11_directory_health_checks_identity_without_requesting_device_access() -> Result<()> {
    let root = tempfile::tempdir()?;
    let target = directory(root.path(), "local");
    let result = target.mounted(true, |volume| {
        volume.scrub(&mut |_| panic!("directory targets have no scrub progress"))?;
        fs::remove_file(volume.root().join(".plugbak-id"))?;
        assert!(volume.health().is_err());
        assert!(volume.inherit(&mut Command::new("/bin/sh")).is_err());
        Ok(())
    });
    assert!(result.is_err());
    assert!(fs::read_dir(root.path())?.next().is_none());
    Ok(())
}

#[test]
fn s11_smart_distinguishes_failure_unsupported_and_unknown() -> Result<()> {
    let healthy = br#"{
        "smartctl":{"version":[7,4],"exit_status":0},
        "device":{"name":"/dev/sdb","type":"sat","protocol":"ATA"},
        "smart_support":{"available":true,"enabled":true},
        "smart_status":{"passed":true}
    }"#;
    check_smart(0, healthy)?;
    let refused = |status, report: &[u8]| check_smart(status, report).unwrap_err().to_string();
    assert!(
        refused(
            8,
            br#"{"smartctl":{"exit_status":8},"smart_status":{"passed":false}}"#
        )
        .contains("failed")
    );
    assert!(refused(8, healthy).contains("failed"));
    assert!(
        refused(
            0,
            br#"{"smartctl":{"exit_status":0},"smart_status":{"passed":false}}"#
        )
        .contains("failed")
    );
    assert!(refused(2, br#"{"smartctl":{"exit_status":2,"output":["/dev/sdb: Unknown USB bridge [0x0bc2:0xab21]"]}}"#).contains("unsupported"));
    assert!(refused(2, br#"{"smartctl":{"exit_status":2,"messages":[{"string":"/dev/sdb: Unknown USB bridge [0x0bc2:0xab21]","severity":"error"}]}}"#).contains("unsupported"));
    assert!(
        refused(
            0,
            br#"{"smartctl":{"exit_status":0},"smart_support":{"available":false}}"#
        )
        .contains("unsupported")
    );
    assert!(refused(2, br#"{"smartctl":{"exit_status":2,"messages":[{"string":"Smartctl open device: /dev/sdb failed: Permission denied","severity":"error"}]}}"#).contains("unknown"));
    assert!(refused(2, healthy).contains("unknown"));
    assert!(refused(0, br#"{"smartctl":{"exit_status":0},"smart_support":{"available":true,"enabled":false},"smart_status":{"passed":true}}"#).contains("unknown"));
    assert!(
        refused(
            0,
            br#"{"smartctl":{"exit_status":2},"smart_status":{"passed":true}}"#
        )
        .contains("unknown")
    );
    assert!(refused(0, br#"{"smartctl":{"exit_status":0}}"#).contains("unknown"));
    assert!(refused(0, b"").contains("unknown"));
    Ok(())
}

#[test]
fn s11_btrfs_requires_complete_counters_for_one_device() -> Result<()> {
    let stats = "[/dev/sdb1].write_io_errs    0
[/dev/sdb1].read_io_errs     0
[/dev/sdb1].flush_io_errs    0
[/dev/sdb1].corruption_errs  0
[/dev/sdb1].generation_errs  0\n";
    check_device_stats(stats)?;
    assert!(check_device_stats("").is_err());
    assert!(
        check_device_stats(&stats.replace("corruption_errs  0", "corruption_errs  4")).is_err()
    );
    assert!(
        check_device_stats(&stats.replace("generation_errs  0", "generation_errs  ?")).is_err()
    );
    assert!(check_device_stats(stats.split_once('\n').unwrap().1).is_err());
    assert!(check_device_stats(&stats.replacen("/dev/sdb1", "/dev/sdc1", 1)).is_err());
    Ok(())
}

#[test]
fn s11_finished_scrubs_still_fail_on_corrected_or_unverified_errors() -> Result<()> {
    let raw = "
Scrub device /dev/sdb1 (id 1) done
Scrub started:    Wed Feb 18 03:26:41 2026
Status:           finished
Duration:         0:01:42
    data_extents_scrubbed: 48
    tree_extents_scrubbed: 102
    data_bytes_scrubbed: 1310720
    tree_bytes_scrubbed: 1671168
    read_errors: 0
    csum_errors: 0
    verify_errors: 0
    no_csum: 0
    csum_discards: 0
    super_errors: 0
    malloc_errors: 0
    uncorrectable_errors: 0
    unverified_errors: 0
    corrected_errors: 0
    last_physical: 4512808960\n";
    check_scrub(raw)?;
    for key in [
        "corrected_errors",
        "unverified_errors",
        "uncorrectable_errors",
        "csum_errors",
        "malloc_errors",
    ] {
        let field = format!("{key}: 0");
        assert!(
            check_scrub(&raw.replace(&field, &format!("{key}: 1"))).is_err(),
            "{key}"
        );
        assert!(
            check_scrub(&raw.replace(&field, "")).is_err(),
            "{key} missing"
        );
    }
    assert!(check_scrub(&raw.replace("finished", "aborted")).is_err());
    assert!(check_scrub(&raw.repeat(2)).is_err());
    assert!(check_scrub("Status: finished\nError summary: no errors found").is_err());
    Ok(())
}

#[test]
fn targets_require_explicit_identity_and_unambiguous_paths() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path();
    let config = format!("type='directory'\npath='{}'\nid='home'", path.display());
    let target: Target = toml::from_str(&config)?;
    target.validate()?;
    assert_eq!(target.path(), path);
    assert_eq!(target.id(), "home");
    assert!(toml::from_str::<Target>(&format!("{config}\nuuid='ignored'")).is_err());
    assert!(directory(path, "wrong\nid").validate().is_err());
    for invalid in [
        "/",
        "backup",
        "/tmp/../mnt",
        "/tmp/./backup",
        "/tmp//backup",
    ] {
        assert!(
            directory(Path::new(invalid), "home").validate().is_err(),
            "{invalid}"
        );
    }
    let physical = format!(
        "type='btrfs'\npath='{}'\nid='home'\nuuid='../../dev/sda'",
        path.display()
    );
    assert!(toml::from_str::<Target>(&physical)?.validate().is_err());
    Ok(())
}
