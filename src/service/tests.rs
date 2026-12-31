use super::*;
use std::os::unix::fs::symlink;

pub(super) fn image() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    for dir in [
        "etc/systemd/system",
        "usr/local/bin",
        "var/lib/plugbak",
        "archive",
    ] {
        fs::create_dir_all(root.path().join(dir)).unwrap();
    }
    fs::write(
        root.path().join("draft.toml"),
        include_str!("../../config.example.toml"),
    )
    .unwrap();
    root
}

fn install_files(site: &Site<'_>) {
    let cfg = site.config(Some(&site.0.join("draft.toml"))).unwrap();
    site.place(&cfg, true, File::open("/proc/self/exe").unwrap())
        .unwrap();
}

#[test]
fn removal_keeps_credentials_configuration_history_and_backup_even_on_reinstall() {
    let root = image();
    let site = Site(root.path());
    let lease = site.lock(true).unwrap();
    assert!(site.lock(false).is_err());
    install_files(&site);
    drop(lease);
    let saved = site.path(SYSTEM_CONFIG);
    let original = fs::read(&saved).unwrap();
    assert!(site.config(Some(&root.path().join("draft.toml"))).is_err());
    let env = site.path("/etc/plugbak/system.env");
    let state = site.path("/var/lib/plugbak/task.json");
    let archive = site.path("/archive/only-copy");
    for path in [&env, &state, &archive] {
        fs::write(path, b"preserve these bytes").unwrap();
    }
    let job = directory(&site.path(PRIVATE)).unwrap();
    job.try_lock_shared().unwrap();
    assert!(site.lock(false).is_err());
    drop(job);
    let _lease = site.lock(false).unwrap();
    site.remove().unwrap();
    fs::remove_file(site.path(RECEIPT)).unwrap();
    assert!(COMPONENTS.iter().all(|name| !site.path(name).exists()));
    let cfg = site.config(None).unwrap();
    site.place(&cfg, false, File::open("/proc/self/exe").unwrap())
        .unwrap();
    assert_eq!(fs::read(&saved).unwrap(), original);
    for path in [&env, &state, &archive] {
        assert_eq!(fs::read(path).unwrap(), b"preserve these bytes");
    }
    assert_eq!(
        digest(&site.path(COMPONENTS[0])).unwrap(),
        digest_file(&File::open("/proc/self/exe").unwrap()).unwrap()
    );
}

#[test]
fn a_modified_component_or_link_blocks_the_whole_removal() {
    let root = image();
    let site = Site(root.path());
    let _lease = site.lock(true).unwrap();
    install_files(&site);
    let binary = site.path(COMPONENTS[0]);
    let service = site.path(COMPONENTS[1]);
    let timer = site.path(COMPONENTS[2]);
    fs::write(&binary, b"replacement").unwrap();
    assert!(site.remove().is_err());
    assert_eq!(fs::read(&timer).unwrap(), TIMER);
    assert_eq!(fs::read(&service).unwrap(), SERVICE);
    fs::remove_file(&binary).unwrap();
    let other = root.path().join("other");
    fs::rename(&service, &other).unwrap();
    symlink(&other, &service).unwrap();
    assert!(site.remove().is_err());
    assert!(service.is_symlink() && timer.is_file());
    assert_eq!(fs::read(other).unwrap(), SERVICE);
}

#[test]
fn refuses_unowned_installs_dangling_destinations_and_redirected_system_directories() {
    let root = image();
    let site = Site(root.path());
    let _lease = site.lock(true).unwrap();
    let timer = site.path(COMPONENTS[2]);
    let victim = site.path("/archive/not-an-installation");
    symlink(&victim, &timer).unwrap();
    let cfg = site.config(Some(&root.path().join("draft.toml"))).unwrap();
    assert!(
        site.place(&cfg, true, File::open("/proc/self/exe").unwrap())
            .is_err()
    );
    assert!(timer.is_symlink() && !victim.exists());
    assert!(!site.path(RECEIPT).exists() && !site.path(SYSTEM_CONFIG).exists());
    fs::remove_file(&timer).unwrap();
    fs::write(&timer, TIMER).unwrap();
    assert!(site.remove().is_err());
    assert_eq!(fs::read(&timer).unwrap(), TIMER);
    drop(_lease);
    fs::remove_dir(site.path("/usr/local/bin")).unwrap();
    symlink(site.path("/archive"), site.path("/usr/local/bin")).unwrap();
    assert!(site.lock(true).is_err());
    assert!(!site.path("/archive/plugbak").exists());
}
