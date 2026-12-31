use super::super::tests::image;
use super::*;
use std::os::unix::fs::symlink;

fn candidate(site: &Site<'_>, data: &[u8]) -> Option<File> {
    let path = site.0.join("candidate");
    fs::write(&path, data).unwrap();
    Some(File::open(path).unwrap())
}

fn deployment() -> tempfile::TempDir {
    let root = image();
    let site = Site(root.path());
    let _lease = site.lock(true).unwrap();
    let cfg = site.config(Some(&root.path().join("draft.toml"))).unwrap();
    site.place(&cfg, true, candidate(&site, b"v1").unwrap())
        .unwrap();
    root
}

fn sync(site: &Site<'_>, data: &[u8]) -> Result<()> {
    site.update(candidate(site, data), &mut |_| Ok(()))
}

fn rollback(site: &Site<'_>) -> Result<()> {
    site.update(None, &mut |_| Ok(()))
}

#[test]
fn manager_ignores_timers_and_checks_running_and_queued_unconfigured_jobs() {
    let timers = "plugbak@media.timer loaded active waiting Backup timer\n\
                  plugbak@x.service loaded failed failed Old failed job";
    check_services(
        timers,
        "91 plugbak@x.timer start running\n11 other.service start waiting",
    )
    .unwrap();
    assert!(check_services("plugbak@removed.service loaded activating start Backup", "").is_err());
    assert!(check_services("plugbak@x.service loaded active running Backup", "").is_err());
    assert!(check_services(timers, "12 plugbak@removed.service start waiting").is_err());
}

#[test]
fn detection_requires_a_complete_safe_install_and_ignores_preserved_config() {
    let root = deployment();
    let site = Site(root.path());
    let uid = rustix::process::geteuid().as_raw();
    assert!(site.detect(uid).unwrap());
    assert!(site.detect(uid.wrapping_add(1)).is_err());
    let timer = site.path(COMPONENTS[2]);
    let saved = site.0.join("saved");
    fs::rename(&timer, &saved).unwrap();
    assert!(site.detect(uid).is_err());
    symlink(&saved, &timer).unwrap();
    assert!(site.detect(uid).is_err());
    assert!(sync(&site, b"v2").is_err());
    assert_eq!(fs::read(&saved).unwrap(), TIMER);
    fs::remove_file(timer).unwrap();
    site.remove().unwrap();
    assert!(!site.detect(uid).unwrap());
}

#[test]
fn rollback_restores_the_whole_generation_and_preserves_timer_links_and_data() {
    let root = deployment();
    let site = Site(root.path());
    let _lease = site.lock(false).unwrap();
    let env = site.path("/etc/plugbak/personal.env");
    let state = site.path("/var/lib/plugbak/personal.json");
    let backup = site.path("/archive/only-copy");
    for path in [&env, &state, &backup] {
        fs::write(path, b"untouched").unwrap();
    }
    let config = fs::read(site.path(SYSTEM_CONFIG)).unwrap();
    let enabled = site.path("/etc/systemd/system/timers.target.wants/plugbak@personal.timer");
    fs::create_dir(enabled.parent().unwrap()).unwrap();
    symlink(site.path(COMPONENTS[2]), &enabled).unwrap();
    fs::write(site.path(COMPONENTS[1]), b"v1-service").unwrap();
    fs::write(site.path(COMPONENTS[2]), b"v1-timer").unwrap();
    let original = site.hashes().unwrap();
    let record = site.path(RECEIPT);
    fs::write(&record, serde_json::to_vec(&original).unwrap()).unwrap();
    sync(&site, b"v2").unwrap();
    let updated = [hash(b"v2"), hash(SERVICE), hash(TIMER)];
    assert_eq!(site.hashes().unwrap(), updated);
    assert_eq!(receipt(&record).unwrap(), updated);
    site.update(candidate(&site, b"v2"), &mut |_| {
        panic!("unexpected reload")
    })
    .unwrap();
    rollback(&site).unwrap();
    assert_eq!(site.hashes().unwrap(), original);
    assert_eq!(receipt(&record).unwrap(), original);
    assert_eq!(fs::read(&enabled).unwrap(), b"v1-timer");
    rollback(&site).unwrap();
    assert_eq!(site.hashes().unwrap(), updated);
    assert_eq!(fs::read_link(&enabled).unwrap(), site.path(COMPONENTS[2]));
    fs::remove_file(enabled).unwrap();
    site.remove().unwrap();
    assert!(!site.path(ROLLBACK).exists());
    assert_eq!(fs::read(site.path(SYSTEM_CONFIG)).unwrap(), config);
    for path in [&env, &state, &backup] {
        assert_eq!(fs::read(path).unwrap(), b"untouched");
    }
}

#[test]
fn reload_failure_restores_live_files_and_preserves_the_last_good_rollback() {
    let root = deployment();
    let site = Site(root.path());
    sync(&site, b"v2").unwrap();
    let original = site.hashes().unwrap();
    let mut calls = 0;
    let result = site.update(candidate(&site, b"v3"), &mut |_| {
        calls += 1;
        if calls == 1 {
            assert_eq!(fs::read(site.path(SYSTEM_BIN))?, b"v3");
            bail!("reload failed");
        }
        ensure!(site.hashes()? == original);
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(calls, 2);
    assert!(!site.path(PENDING).exists());
    assert_eq!(receipt(&site.path(RECEIPT)).unwrap(), original);
    rollback(&site).unwrap();
    assert_eq!(fs::read(site.path(SYSTEM_BIN)).unwrap(), b"v1");
}

#[test]
fn failed_recovery_blocks_sync_and_uninstall_until_manual_recovery_succeeds() {
    let root = deployment();
    let site = Site(root.path());
    let original = site.hashes().unwrap();
    assert!(
        site.update(candidate(&site, b"v2"), &mut |_| bail!("reload failed"))
            .is_err()
    );
    assert!(site.path(PENDING).is_dir());
    assert!(sync(&site, b"v3").is_err());
    assert!(site.remove().is_err());
    rollback(&site).unwrap();
    assert_eq!(site.hashes().unwrap(), original);
    assert!(!site.path(PENDING).exists());
}

#[test]
fn interrupted_recovery_accepts_only_the_two_recorded_versions_of_each_file() {
    let root = deployment();
    let site = Site(root.path());
    sync(&site, b"v2").unwrap();
    let change = Change {
        before: site.hashes().unwrap(),
        after: [hash(b"v3"), hash(b"v3-service"), hash(TIMER)],
        legacy: false,
    };
    site.save(&change).unwrap();
    let record = site.path(RECEIPT);
    fs::write(&record, serde_json::to_vec(&change.after).unwrap()).unwrap();
    fs::rename(site.path(ROLLBACK), site.path(PENDING).join(OLDER)).unwrap();
    let exe = site.path(SYSTEM_BIN);
    fs::write(&exe, b"unknown").unwrap();
    assert!(rollback(&site).is_err());
    assert_eq!(fs::read(&exe).unwrap(), b"unknown");
    fs::write(&exe, b"v3").unwrap();
    rollback(&site).unwrap();
    assert_eq!(site.hashes().unwrap(), change.before);
    assert_eq!(receipt(&record).unwrap(), change.before);
    rollback(&site).unwrap();
    assert_eq!(fs::read(&exe).unwrap(), b"v1");
}

#[test]
fn refuses_drift_and_never_deletes_unknown_or_redirected_rollback_files() {
    let root = deployment();
    let site = Site(root.path());
    let record = site.path(RECEIPT);
    fs::set_permissions(&record, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(sync(&site, b"v2").is_err());
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
    let service = site.path(COMPONENTS[1]);
    fs::write(&service, b"manual edit").unwrap();
    assert!(sync(&site, b"v2").is_err());
    assert_eq!(fs::read(&service).unwrap(), b"manual edit");
    fs::write(&service, SERVICE).unwrap();
    let saved = site.path(ROLLBACK);
    let archive = site.path("/archive");
    symlink(&archive, &saved).unwrap();
    assert!(sync(&site, b"v2").is_err());
    fs::remove_file(&saved).unwrap();
    sync(&site, b"v2").unwrap();
    let unknown = saved.join("unrelated");
    fs::write(&unknown, b"keep").unwrap();
    assert!(site.remove().is_err());
    assert!(sync(&site, b"v3").is_err());
    assert_eq!(fs::read(&unknown).unwrap(), b"keep");
    fs::remove_file(unknown).unwrap();
    fs::write(component(&saved, 0), b"tampered").unwrap();
    assert!(rollback(&site).is_err());
    assert!(site.remove().is_err());
    assert_eq!(fs::read(site.path(SYSTEM_BIN)).unwrap(), b"v2");
}

#[test]
fn legacy_requires_original_units_and_a_recognized_binary_before_any_adoption() {
    let root = deployment();
    let site = Site(root.path());
    let record = site.path(RECEIPT);
    fs::remove_file(&record).unwrap();
    assert!(sync(&site, b"v2").is_err());
    assert!(!site.path(PENDING).exists());
    let exe = site.path(SYSTEM_BIN);
    // Keep a small fixture with the original CLI's embedded descriptions.
    let mut old = vec![0; 64];
    File::open("/proc/self/exe")
        .unwrap()
        .read_exact(&mut old)
        .unwrap();
    old.extend_from_slice(
        b"Verified Linux backups for removable disks\0\
          Scheduler entry point: daily backup, monthly drill and Btrfs scrub\0/etc/plugbak.toml",
    );
    fs::write(&exe, &old).unwrap();
    let timer = site.path(COMPONENTS[2]);
    fs::write(&timer, b"not the original").unwrap();
    assert!(sync(&site, b"v2").is_err());
    assert_eq!(fs::read(&exe).unwrap(), old);
    fs::write(&timer, TIMER).unwrap();
    assert!(
        site.update(candidate(&site, b"v2"), &mut |managed| {
            ensure!(!managed, "injected failure");
            Ok(())
        })
        .is_err()
    );
    assert!(!record.exists() && !site.path(PENDING).exists());
    assert_eq!(fs::read(&exe).unwrap(), old);
    sync(&site, b"v2").unwrap();
    assert_eq!(receipt(&record).unwrap(), site.hashes().unwrap());
    rollback(&site).unwrap();
    assert_eq!(fs::read(&exe).unwrap(), old);
    assert_eq!(receipt(&record).unwrap(), site.hashes().unwrap());
}
