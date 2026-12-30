//! The wizard is exercised in a private PTY, not by calling its input helpers.
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{PermissionsExt, symlink},
    },
    path::PathBuf,
    process::{Command, Output},
    time::{Duration, Instant},
};
use tempfile::TempDir;

struct Lab {
    dir: TempDir,
    out: PathBuf,
}
impl Lab {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for name in ["home/docs/临时", "home/照片 集", "disk"] {
            fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        fs::write(dir.path().join("home/docs/报告"), b"first version").unwrap();
        fs::write(dir.path().join("home/docs/临时/private"), b"not backed up").unwrap();
        let out = dir.path().join("plugbak.local.toml");
        Self { dir, out }
    }
    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_plugbak"));
        c.current_dir(self.dir.path())
            .env("HOME", self.dir.path().join("home"))
            .env_remove("XDG_STATE_HOME")
            .env_remove("PLUGBAK_FAULT")
            .env("NO_COLOR", "1");
        let tools = self.dir.path().join("tools");
        if tools.is_dir() {
            c.env("PATH", tools);
        }
        c
    }
    fn checked(&self, args: &[&str]) -> Output {
        let out = self
            .cmd()
            .arg("--config")
            .arg(&self.out)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }
    fn session(&self, args: &[&str], answers: &[&str], race: bool) -> (bool, String) {
        let (mut a, mut b) = (-1, -1);
        let size = libc::winsize {
            ws_row: 30,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty returns two new descriptors, each owned by one File.
        let (mut master, slave) = unsafe {
            assert_eq!(
                libc::openpty(
                    &mut a,
                    &mut b,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    &size
                ),
                0
            );
            (File::from_raw_fd(a), File::from_raw_fd(b))
        };
        let mut child = self
            .cmd()
            .arg("init")
            .args(args)
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave)
            .spawn()
            .unwrap();
        let mut bytes = vec![];
        let mut fd = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let end = Instant::now() + Duration::from_secs(6);
        let mut sent = false;
        let mut raced = false;
        while Instant::now() < end {
            // SAFETY: one valid pollfd, tied to the live master.
            if unsafe { libc::poll(&mut fd, 1, 500) } <= 0 {
                continue;
            }
            let mut buf = [0; 4096];
            match master.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&buf[..n]),
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) => panic!("{e}"),
            }
            let text = String::from_utf8_lossy(&bytes);
            if !sent && text.contains('›') {
                sent = true;
                let mut input = answers.join("\n");
                if !answers.is_empty() {
                    input.push('\n');
                }
                if !race {
                    input.push('\x04');
                }
                master.write_all(input.as_bytes()).unwrap();
            }
            if race && !raced && text.contains("确认保存") {
                fs::write(&self.out, b"someone else's config").unwrap();
                master.write_all(b"y\n").unwrap();
                raced = true;
            }
        }
        if Instant::now() >= end {
            let _ = child.kill();
        }
        let result = child.wait().unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(Instant::now() < end, "wizard stalled: {text}");
        assert!(!race || raced, "missing confirmation: {text}");
        assert!(!text.contains('\x1b'));
        (result.success(), text)
    }
    fn no_target_writes(&self) {
        assert!(
            fs::read_dir(self.dir.path().join("disk"))
                .unwrap()
                .next()
                .is_none()
        );
        assert!(!self.dir.path().join("home/.local").exists());
    }
}

#[test]
fn a_first_time_user_can_create_check_enroll_backup_and_restore_without_editing_toml() {
    let lab = Lab::new();
    let (ok, screen) = lab.session(
        &[],
        &[
            "",
            "",
            "",
            "",
            "disk",
            "",
            "docs",
            "1",
            "docs/临时",
            "4",
            "照片 集",
            "2",
            "90",
            "",
            "",
            "",
            "",
            "y",
        ],
        false,
    );
    assert!(ok && lab.out.is_file(), "{screen}");
    assert!(screen.contains("确认保存") && screen.contains("90 天") && screen.contains("排除"));
    assert_eq!(
        lab.out.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    lab.no_target_writes();
    lab.checked(&["check-config"]);
    lab.checked(&["enroll", "media"]);
    lab.checked(&["tick", "personal"]);
    assert!(!lab.dir.path().join("disk/PlugBak/snapshots").exists());
    lab.checked(&["run", "personal"]);
    let history: serde_json::Value =
        serde_json::from_slice(&lab.checked(&["history", "personal", "--json"]).stdout).unwrap();
    let id = history[0]["id"].as_str().unwrap();
    lab.checked(&["restore", "personal", id, "docs/报告", "recovered"]);
    assert_eq!(
        fs::read(lab.dir.path().join("recovered")).unwrap(),
        b"first version"
    );
    let data = lab
        .dir
        .path()
        .join("disk/PlugBak/snapshots/personal")
        .join(id)
        .join("data");
    assert!(data.join("照片 集").is_dir());
    assert!(!data.join("docs/临时").exists());
}

#[test]
fn cancel_eof_dry_run_and_declining_never_write() {
    let lab = Lab::new();
    let answers = ["", "", "", "", "disk", "", "docs", "", "", "", "", ""];
    for input in [
        &[":q"][..],
        &["1", "personal"][..],
        &answers[..],
        &["", "", "", "", "disk", "", "docs", "", "", "", "", "", "n"][..],
    ] {
        let (_, screen) = lab.session(&[], input, false);
        assert!(screen.contains("取消"), "{screen}");
        assert!(!lab.out.exists());
    }
    let (ok, screen) = lab.session(&["--dry-run"], &answers, false);
    assert!(
        ok && screen.contains("仅预览") && screen.contains("[jobs.personal]"),
        "{screen}"
    );
    assert!(!lab.out.exists());
    lab.no_target_writes();
}

#[test]
fn init_refuses_existing_files_dangling_links_and_late_conflicts() {
    let lab = Lab::new();
    fs::write(&lab.out, b"keep this").unwrap();
    let (ok, _) = lab.session(&[], &[], false);
    assert!(!ok);
    assert_eq!(fs::read(&lab.out).unwrap(), b"keep this");
    fs::remove_file(&lab.out).unwrap();
    symlink("absent", &lab.out).unwrap();
    let (ok, _) = lab.session(&[], &[], false);
    assert!(!ok && lab.out.is_symlink());
    assert!(!lab.dir.path().join("absent").exists());
    fs::remove_file(&lab.out).unwrap();
    let (ok, _) = lab.session(
        &[],
        &["", "", "", "", "disk", "", "docs", "", "", "", "", ""],
        true,
    );
    assert!(!ok);
    assert_eq!(fs::read(&lab.out).unwrap(), b"someone else's config");
    lab.no_target_writes();
}

#[test]
fn back_and_correction_keep_other_answers_and_reuse_one_target() {
    let lab = Lab::new();
    let inputs = [
        "1",
        "wrong",
        ":b",
        "first",
        "1",
        "storage",
        "disk",
        "",
        "../escape",
        "docs",
        "3",
        "zero",
        "30",
        "docs",
        "",
        "3",
        "y",
        "1",
        "other",
        "4",
        "",
        "照片 集",
        "1",
        "",
        "3",
        "n",
        "",
        "yes",
    ];
    let (ok, screen) = lab.session(&["--config", "chosen.local.toml"], &inputs, false);
    assert!(ok, "{screen}");
    let cfg = lab.dir.path().join("chosen.local.toml");
    assert!(!lab.out.exists() && cfg.is_file(), "{screen}");
    let result = lab
        .cmd()
        .arg("--config")
        .arg(&cfg)
        .args(["check-config", "--json"])
        .output()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap(),
        serde_json::json!({"targets":1,"jobs":2})
    );
    let raw = fs::read_to_string(cfg).unwrap();
    assert!(raw.contains("[jobs.first]") && raw.contains("[jobs.other]") && !raw.contains("wrong"));
    assert!(raw.contains("days = 30") && !raw.contains("../escape"));
    lab.no_target_writes();
}

#[test]
fn discovery_only_offers_eligible_volumes_and_uses_the_chosen_uuid() {
    let lab = Lab::new();
    // Isolate the lsblk process boundary: never enumerate a developer's actual devices.
    let tools = lab.dir.path().join("tools");
    fs::create_dir(&tools).unwrap();
    let listing = tools.join("lsblk");
    fs::write(&listing,r#"#!/bin/sh
printf '%s\n' '{"blockdevices":[
{"path":"/dev/system","type":"part","fstype":"btrfs","size":2147483648,"uuid":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","ro":false,"mountpoints":["/"]},
{"path":"/dev/testdrive","type":"part","fstype":"btrfs","size":4294967296,"uuid":"bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb","ro":false,"label":"Archive","mountpoints":[null]}]}'
"#).unwrap();
    fs::set_permissions(&listing, fs::Permissions::from_mode(0o700)).unwrap();
    let (ok, screen) = lab.session(
        &[],
        &[
            "2",
            "",
            "2",
            "1",
            "",
            "disk",
            "~",
            "/host/kopia.config",
            "docs/报告",
            "3",
            "n",
            "",
            "y",
        ],
        false,
    );
    assert!(
        ok && screen.contains("/dev/testdrive") && !screen.contains("/dev/system"),
        "{screen}"
    );
    let cfg = fs::read_to_string(&lab.out).unwrap();
    assert!(cfg.contains("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"));
    assert!(!cfg.contains("/dev/testdrive"));
    lab.checked(&["check-config"]);
    lab.no_target_writes();
}

#[test]
fn absent_exclusions_use_the_same_choice_as_existing_paths() {
    let lab = Lab::new();
    let (ok, screen) = lab.session(
        &[],
        &[
            "",
            "",
            "",
            "",
            "disk",
            "",
            "docs/",
            "",
            "docs/future",
            "4",
            "",
            "",
            "",
            "",
            "y",
        ],
        false,
    );
    assert!(ok && lab.out.exists(), "{screen}");
    let cfg = fs::read_to_string(&lab.out).unwrap();
    assert!(cfg.contains("docs/future") && cfg.contains("mode = \"exclude\""));
    lab.no_target_writes();
}

#[test]
fn offline_btrfs_kopia_writes_only_host_paths_and_never_reads_a_password() {
    let lab = Lab::new();
    let secret_path = lab.dir.path().join("repo.config");
    fs::write(&secret_path, b"not a config; never read or print this").unwrap();
    let uuid = "11111111-2222-4333-8444-555555555555";
    let (ok, screen) = lab.session(
        &[],
        &[
            "2",
            "",
            "3",
            "",
            "invalid",
            uuid,
            "disk",
            "~",
            secret_path.to_str().unwrap(),
            "docs/报告",
            "2",
            "n",
            "",
            "-",
            "y",
        ],
        false,
    );
    assert!(ok && lab.out.exists(), "{screen}");
    lab.checked(&["check-config"]);
    let raw = fs::read_to_string(&lab.out).unwrap();
    assert!(raw.contains(uuid) && raw.contains("weekly") && raw.contains("docs/报告"));
    assert!(!raw.contains("never read") && !screen.contains("never read"));
    assert_eq!(
        fs::read(&secret_path).unwrap(),
        b"not a config; never read or print this"
    );
    assert!(!secret_path.with_extension("config.plugbak-id").exists());
    lab.no_target_writes();
}

#[test]
fn no_terminal_or_requested_json_cannot_authorize_writes() {
    let lab = Lab::new();
    let out = lab.cmd().arg("init").output().unwrap();
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("交互终端"));
    let (ok, screen) = lab.session(&["--json"], &[], false);
    assert!(!ok && screen.contains("--json"));
    assert!(!lab.out.exists());
    lab.no_target_writes();
}

#[test]
fn setup_rejects_symlink_parents_and_overlapping_data_before_writing() {
    let lab = Lab::new();
    symlink("disk", lab.dir.path().join("alias")).unwrap();
    let (ok, _) = lab.session(&["--config", "alias/output.toml"], &[], false);
    assert!(!ok);
    let (ok, screen) = lab.session(
        &[],
        &["", "", "", "", "alias", "home/docs", "~", "docs", ":q"],
        false,
    );
    assert!(
        ok && screen.contains("符号链接") && screen.contains("互相包含"),
        "{screen}"
    );
    assert!(!lab.out.exists());
    assert!(!lab.dir.path().join("home/docs/.plugbak-id").exists());
    lab.no_target_writes();
}
