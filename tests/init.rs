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
    xdg: Option<PathBuf>,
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
        Self {
            dir,
            out,
            xdg: None,
        }
    }
    fn common_dirs(&self) -> PathBuf {
        let home = self.dir.path().join("home");
        for name in ["Documents", "Pictures", "Videos", "Music"] {
            fs::create_dir(home.join(name)).unwrap();
        }
        home
    }
    fn config(&self) -> serde_json::Value {
        toml::from_str(&fs::read_to_string(&self.out).unwrap()).unwrap()
    }
    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_plugbak"));
        c.current_dir(self.dir.path())
            .env("HOME", self.dir.path().join("home"))
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env("TERM", "xterm")
            .env_remove("PLUGBAK_FAULT")
            .env("NO_COLOR", "1");
        if let Some(dir) = &self.xdg {
            c.env("XDG_CONFIG_HOME", dir);
        }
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
        self.run_pty(
            std::iter::once("init").chain(args.iter().copied()),
            answers,
            race,
        )
    }
    fn interactive(&self, args: &[&str], answers: &[&str], race: bool) -> (bool, String) {
        self.run_pty(args.iter().copied(), answers, race)
    }
    fn run_pty<'a>(
        &self,
        args: impl Iterator<Item = &'a str>,
        answers: &[&str],
        race: bool,
    ) -> (bool, String) {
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
        // Drop the Command's slave descriptors before waiting for PTY hangup.
        let mut child = self
            .cmd()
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
#[ignore = "run in an isolated environment without /etc/plugbak.toml"]
fn first_launch_distinguishes_unknown_configs_from_explicit_read_only_choices() {
    let lab = Lab::new();
    lab.common_dirs();
    let plain = lab.cmd().output().unwrap();
    assert!(!plain.status.success() && plain.stdout.is_empty());
    assert!(String::from_utf8_lossy(&plain.stderr).contains("plugbak init"));
    for args in [&["--config", "missing.toml"][..], &["--json"], &["status"]] {
        let (ok, text) = lab.interactive(args, &["1", "", "1", "disk", "", "y"], false);
        assert!(!ok && !text.contains('›') && !lab.out.exists(), "{text}");
    }
    let (ok, text) = lab.interactive(&[], &["2", ":q"], false);
    assert!(
        ok && text.contains("备份方式") && !lab.out.exists(),
        "{text}"
    );
    let (ok, text) = lab.interactive(&[], &["4"], false);
    assert!(ok && text.contains("可用") && !lab.out.exists(), "{text}");
    let (ok, text) = lab.interactive(&[], &["", "1,3", "1", "disk", "", "y"], false);
    assert!(ok && lab.out.is_file(), "{text}");
    let saved = fs::read(&lab.out).unwrap();
    let (ok, text) = lab.interactive(&[], &["3", ":b", ":q"], false);
    assert!(ok && !text.contains("personal"), "{text}");
    let (ok, text) = lab.interactive(&[], &["3", ""], false);
    assert!(ok && text.contains("personal"), "{text}");
    let (ok, text) = lab.interactive(&[], &["1", "plugbak.local.toml", ":q"], false);
    assert!(ok && fs::read(&lab.out).unwrap() == saved, "{text}");
    lab.no_target_writes();
}

#[test]
fn update_never_takes_piped_input_or_conflicting_actions_as_approval() {
    let lab = Lab::new();
    for args in [
        &["update"][..],
        &["update", "--system", "--rollback"],
        &["update", "--check", "--system"],
        &["update", "--config", "alternate.toml"],
        &["update", "--json"],
    ] {
        let out = lab.cmd().args(args).output().unwrap();
        assert!(!out.status.success() && out.stdout.is_empty(), "{args:?}");
    }
    assert!(!lab.out.exists());
    lab.no_target_writes();
}

#[test]
fn uninstall_preview_does_not_open_a_config_or_grant_permission_to_remove() {
    let lab = Lab::new();
    fs::write(&lab.out, "not a trusted configuration").unwrap();
    let preview = lab.cmd().arg("uninstall").output().unwrap();
    let text = String::from_utf8(preview.stdout).unwrap();
    assert!(preview.status.success() && text.contains("--confirm") && text.contains("保留"));
    assert!(
        !lab.cmd()
            .args(["uninstall", "--config", "plugbak.local.toml"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(
        fs::read_to_string(&lab.out).unwrap(),
        "not a trusted configuration"
    );
    lab.no_target_writes();
}

#[test]
fn quick_shows_paths_and_retention_before_target_choice_and_saves_manual_defaults() {
    let lab = Lab::new();
    let home = lab.common_dirs();
    let (ok, screen) = lab.interactive(&["init", "--quick"], &["", "1", "disk", "", "y"], false);
    assert!(ok && lab.out.is_file(), "{screen}");
    let (menu, _) = screen.split_once("目标类型").unwrap();
    for name in ["Documents", "Pictures", "Videos", "Music"] {
        assert!(menu.contains(home.join(name).to_str().unwrap()), "{menu}");
    }
    assert!(menu.contains("所有版本") && menu.contains("180 天") && menu.contains("30 天"));
    assert!(menu.contains("删除前最后一版"));
    let config = lab.config();
    assert_eq!(config["targets"]["media"]["type"], "directory");
    assert_eq!(
        config["jobs"]["personal"],
        serde_json::json!({
            "engine": "archive", "target": "media", "source": home, "schedule": "manual",
            "rules": [
                {"path": "Documents", "mode": "archive"},
                {"path": "Pictures", "mode": "archive"},
                {"path": "Videos", "mode": "preserve", "days": 180},
                {"path": "Music", "mode": "preserve", "days": 30}
            ]
        })
    );
    assert!(screen.contains("enroll media") && screen.contains("run personal"));
    assert!(!screen.contains("sudo"));
    lab.checked(&["check-config"]);
    lab.no_target_writes();
}

#[test]
fn quick_honors_localized_xdg_paths_without_duplicating_or_nesting_rules() {
    let mut lab = Lab::new();
    let home = lab.common_dirs();
    let xdg = home.join("设置");
    fs::create_dir(&xdg).unwrap();
    fs::write(
        xdg.join("user-dirs.dirs"),
        format!(
            r#"# Only the four archive categories are relevant.
XDG_DOCUMENTS_DIR="$HOME/docs"
XDG_PICTURES_DIR="$HOME/docs/临时"
XDG_VIDEOS_DIR="{}/照片 集"
XDG_MUSIC_DIR="$HOME/docs"
XDG_DOWNLOAD_DIR="$HOME/Music"
"#,
            home.display()
        ),
    )
    .unwrap();
    lab.xdg = Some(xdg);
    let (ok, screen) = lab.session(&["--quick"], &["", "1", "disk", "", "y"], false);
    assert!(ok && lab.out.is_file(), "{screen}");
    assert_eq!(
        lab.config()["jobs"]["personal"]["rules"],
        serde_json::json!([
            {"path": "docs", "mode": "archive"},
            {"path": "照片 集", "mode": "preserve", "days": 180}
        ])
    );
    lab.no_target_writes();
}

#[test]
fn quick_rejects_disabled_linked_outside_and_unsafe_dirs_then_allows_custom_setup() {
    let lab = Lab::new();
    let home = lab.common_dirs();
    fs::create_dir(home.join(".config")).unwrap();
    fs::create_dir(home.join("bad\u{202e}name")).unwrap();
    symlink("docs", home.join("alias")).unwrap();
    fs::write(
        home.join(".config/user-dirs.dirs"),
        format!(
            r#": > xdg-was-executed
XDG_DOCUMENTS_DIR="$HOME/"
XDG_PICTURES_DIR="$HOME/alias/临时"
XDG_VIDEOS_DIR="{}/disk"
XDG_MUSIC_DIR="$HOME/bad{}name"
"#,
            lab.dir.path().display(),
            '\u{202e}'
        ),
    )
    .unwrap();
    let (ok, screen) = lab.session(
        &["--quick"],
        &["", "", "", "", "disk", "", "docs", "", "", "", "", "", "y"],
        false,
    );
    assert!(
        ok && screen.contains("已转入自定义") && lab.out.is_file(),
        "{screen}"
    );
    assert!(!screen.contains('\u{202e}'));
    assert!(!lab.dir.path().join("xdg-was-executed").exists());
    assert_eq!(
        lab.config()["jobs"]["personal"]["rules"],
        serde_json::json!([{"path": "docs", "mode": "archive"}])
    );
    lab.no_target_writes();
}

#[test]
fn quick_back_replaces_the_selection_and_revalidates_target_config_and_state() {
    let lab = Lab::new();
    lab.common_dirs();
    symlink("disk", lab.dir.path().join("alias")).unwrap();
    let (ok, screen) = lab.session(
        &["--quick"],
        &[
            "c",
            ":b",
            "5",
            "1,1",
            "1",
            "",
            "1",
            "disk",
            "",
            ":b",
            ":b",
            ":b",
            ":b",
            "2, 4",
            "1",
            "alias",
            ".",
            "home/Pictures",
            "disk",
            "disk",
            "home/Music",
            "",
            "yes",
        ],
        false,
    );
    assert!(ok && lab.out.is_file(), "{screen}");
    for message in [
        "备份方式",
        "1 到 4",
        "重复",
        "1 到 3",
        "符号链接",
        "配置应保存在目标之外",
        "互相包含",
        "状态目录不能与目标重叠",
        "状态目录不能与归档来源重叠",
    ] {
        assert!(screen.contains(message), "missing {message}: {screen}");
    }
    assert_eq!(
        lab.config()["jobs"]["personal"]["rules"],
        serde_json::json!([
            {"path": "Pictures", "mode": "archive"},
            {"path": "Music", "mode": "preserve", "days": 30}
        ])
    );
    lab.no_target_writes();
}

#[test]
fn quick_preview_cancel_and_eof_do_not_save_or_follow_symlinks() {
    let lab = Lab::new();
    let home = lab.dir.path().join("home");
    fs::create_dir(home.join("Documents")).unwrap();
    symlink("docs", home.join("Pictures")).unwrap();
    fs::create_dir(home.join(".config")).unwrap();
    fs::write(home.join("hints"), "XDG_DOCUMENTS_DIR=\"$HOME/docs\"\n").unwrap();
    symlink("../hints", home.join(".config/user-dirs.dirs")).unwrap();
    for answers in [
        &[":q"][..],
        &["", "1", "disk", ""][..],
        &["", "1", "disk", "", ""][..],
    ] {
        let (ok, screen) = lab.session(&["--quick"], answers, false);
        assert!(ok && screen.contains("取消"), "{screen}");
        assert!(!lab.out.exists());
    }
    let (ok, screen) = lab.session(&["--quick", "--dry-run"], &["", "1", "disk", ""], false);
    assert!(
        ok && screen.contains("仅预览") && screen.contains("Documents"),
        "{screen}"
    );
    assert!(!screen.contains("Pictures") && !screen.contains("Videos"));
    assert!(!screen.contains("enroll ") && !screen.contains("install --config"));
    assert!(!lab.out.exists());
    lab.no_target_writes();
}

#[test]
fn quick_offline_btrfs_requires_an_account_and_prints_quoted_install_steps_only_after_save() {
    let mut lab = Lab::new();
    lab.common_dirs();
    let user = Command::new("id").arg("-un").output().unwrap();
    assert!(user.status.success());
    let username = std::str::from_utf8(&user.stdout).unwrap().trim();
    let filename = "family's backup.toml";
    lab.out = lab.dir.path().join(filename);
    let uuid = "11111111-2222-4333-8444-555555555555";
    let (ok, screen) = lab.session(
        &["--quick", "--config", filename],
        &[
            "3", "3", "invalid", uuid, "disk", "", "root", username, "-", "y",
        ],
        false,
    );
    assert!(ok && lab.out.is_file(), "{screen}");
    let config = lab.config();
    assert_eq!(config["targets"]["media"]["uuid"], uuid);
    assert_eq!(config["jobs"]["personal"]["schedule"], "daily");
    assert_eq!(config["archive_user"], username);
    assert!(config.get("notify_user").is_none());
    let exe = fs::canonicalize(env!("CARGO_BIN_EXE_plugbak")).unwrap();
    let command = format!(
        "sudo '{}' install --config '{}/family'\\''s backup.toml'",
        exe.to_str().unwrap().replace('\'', "'\\''"),
        lab.dir.path().to_str().unwrap().replace('\'', "'\\''")
    );
    let (before, after) = screen.split_once("已保存").unwrap();
    assert!(
        !before.contains("sudo ") && after.contains(&command),
        "{screen}"
    );
    assert!(after.contains("sudo /usr/local/bin/plugbak enroll media"));
    assert!(!after.contains("sudo plugbak") && after.contains("另行启用"));
    lab.checked(&["check-config"]);
    lab.no_target_writes();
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
