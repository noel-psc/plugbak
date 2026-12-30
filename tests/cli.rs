use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

struct Lab {
    _temp: TempDir,
    disk: PathBuf,
    home: PathBuf,
    config: PathBuf,
    state: PathBuf,
}

impl Lab {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let disk = temp.path().join("disk");
        let home = temp.path().join("home");
        let state = temp.path().join("state");
        let config = temp.path().join("jobs.toml");
        fs::create_dir(&disk).unwrap();
        fs::create_dir_all(home.join("docs")).unwrap();
        fs::create_dir_all(home.join("scratch")).unwrap();
        fs::write(home.join("docs/paper"), b"draft").unwrap();
        fs::write(home.join("scratch/file"), b"temp").unwrap();
        fs::write(
            &config,
            format!(
                r#"
state_dir = {state:?}
[targets.usb]
type = "directory"
path = {disk:?}
id = "test-disk"
[jobs.media]
engine = "archive"
target = "usb"
source = {home:?}
rules = [{{ path = "docs", mode = "archive" }}, {{ path = "scratch", mode = "snapshot", days = 0 }}]
"#
            ),
        )
        .unwrap();
        let lab = Self {
            _temp: temp,
            disk,
            home,
            state,
            config,
        };
        lab.ok(&["enroll", "usb"]);
        lab
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_plugbak"));
        cmd.env_remove("PLUGBAK_FAULT")
            .arg("--config")
            .arg(&self.config)
            .args(args);
        cmd
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.command(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_slice(&self.ok(args).stdout).unwrap()
    }

    fn status(&self) -> Value {
        self.json(&["status", "media", "--json"])
    }

    fn latest(&self) -> String {
        self.status()["last_success"]["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn point(&self, id: &str) -> PathBuf {
        self.disk.join("PlugBak/snapshots/media").join(id)
    }

    fn restore(&self, id: &str, out: &Path) {
        self.ok(&["restore", "media", id, "docs/paper", out.to_str().unwrap()]);
    }

    #[cfg(feature = "fault-injection")]
    fn interrupt(&self, args: &[&str], stage: &str) {
        let result = self
            .command(args)
            .env("PLUGBAK_FAULT", format!("exit:{stage}"))
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(86),
            "{stage}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[test]
fn s04_s12_success_means_the_published_version_is_recoverable() {
    let lab = Lab::new();
    lab.ok(&["run", "media"]);
    let first = lab.latest();
    fs::write(lab.home.join("docs/paper"), b"final").unwrap();
    lab.ok(&["run", "media"]);
    let second = lab.latest();
    assert_ne!(first, second);
    let output = lab.home.join("restored");
    lab.restore(&first, &output);
    assert_eq!(fs::read(&output).unwrap(), b"draft");
    let err = lab
        .command(&[
            "restore",
            "media",
            &second,
            "docs/paper",
            output.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!err.status.success());
    assert_eq!(fs::read(&output).unwrap(), b"draft");
    assert_eq!(
        fs::read(lab.point(&second).join("data/docs/paper")).unwrap(),
        b"final"
    );
}

#[test]
#[cfg(feature = "fault-injection")]
fn s04_s05_s06_interrupted_attempt_never_advances_last_success() {
    for point in ["transfer", "sealed", "renamed", "published", "target-sync"] {
        let lab = Lab::new();
        lab.ok(&["run", "media"]);
        let original = lab.latest();
        fs::write(lab.home.join("docs/paper"), b"final").unwrap();
        lab.interrupt(&["run", "media"], point);
        assert_eq!(lab.latest(), original);
        lab.ok(&["run", "media"]);
        let id = lab.latest();
        assert_ne!(id, original);
        assert_eq!(
            fs::read(lab.point(&id).join("data/docs/paper")).unwrap(),
            b"final"
        );
        lab.ok(&["tick", "media"]);
        assert_eq!(lab.latest(), id);
        assert_eq!(
            fs::read_dir(lab.disk.join("PlugBak/snapshots/media"))
                .unwrap()
                .count(),
            2
        );
        let output = lab.home.join("prior");
        lab.restore(&original, &output);
        assert_eq!(fs::read(output).unwrap(), b"draft");
    }
}

#[test]
#[cfg(feature = "fault-injection")]
fn s04_retry_after_sync_failure_detects_same_size_payload_damage() {
    let lab = Lab::new();
    let result = lab
        .command(&["run", "media"])
        .env("PLUGBAK_FAULT", "target-sync")
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(lab.status()["last_success"].is_null());
    let point = fs::read_dir(lab.disk.join("PlugBak/snapshots/media"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let file = point.join("data/docs/paper");
    let modified = file.metadata().unwrap().modified().unwrap();
    fs::write(&file, b"wrong").unwrap();
    fs::File::open(file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert!(
        !lab.command(&["run", "media"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(lab.status()["last_success"].is_null());
}

#[test]
fn s14_current_free_space_and_projected_balance_are_distinct() {
    use plugbak::archive::Space;
    let enough = Space::from_bytes(1000, 200, 120).unwrap();
    assert!(!enough.needs_cleanup());
    assert!(enough.can_write());
    assert!(!Space::from_bytes(1000, 100, 51).unwrap().needs_cleanup());
    assert!(Space::from_bytes(1000, 99, 49).unwrap().can_write());
    assert!(!Space::from_bytes(1000, 99, 50).unwrap().can_write());
    assert!(Space::from_bytes(1000, 99, 5000).unwrap().needs_cleanup());
    assert!(Space::from_bytes(0, 0, 0).is_err());
}

#[test]
fn s10_s15_cleanup_requires_exact_plan_and_a_healthy_source() {
    let lab = Lab::new();
    lab.ok(&["run", "media"]);
    let old = lab.latest();
    fs::write(lab.home.join("scratch/file"), b"fresh").unwrap();
    lab.ok(&["run", "media"]);
    let plan = lab.json(&["clean", "media", "--json"]);
    let token = plan["token"].as_str().unwrap();
    assert!(lab.point(&old).exists());
    assert!(
        !lab.command(&["clean", "media", "--confirm", "stale"])
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::rename(lab.home.join("docs"), lab.home.join("gone")).unwrap();
    assert!(
        !lab.command(&["clean", "media", "--confirm", token])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(
        fs::read(lab.point(&old).join("data/scratch/file")).unwrap(),
        b"temp"
    );
}

#[test]
#[cfg(feature = "fault-injection")]
fn s03_s05_s17_retirement_can_resume_after_publication_or_rename() {
    for stage in ["preserved", "retired"] {
        let lab = Lab::new();
        lab.ok(&["run", "media"]);
        let first = lab.latest();
        fs::write(lab.home.join("docs/paper"), b"final").unwrap();
        fs::write(lab.home.join("scratch/file"), b"edited").unwrap();
        lab.ok(&["run", "media"]);
        let plan = lab.json(&["clean", "media", "--json"]);
        let args = [
            "clean",
            "media",
            "--confirm",
            plan["token"].as_str().unwrap(),
        ];
        lab.interrupt(&args, stage);
        lab.ok(&["run", "media"]);
        assert!(!lab.point(&first).exists());
        let output = lab.home.join("recovered");
        lab.restore(&first, &output);
        assert_eq!(fs::read(output).unwrap(), b"draft");
        let scratch = lab
            .disk
            .join("PlugBak/preserved/media")
            .join(first)
            .join("data/scratch/file");
        assert!(!scratch.exists());
    }
}

#[test]
fn s01_s06_s09_wrong_target_keeps_last_success_and_queries_do_not_mount() {
    let lab = Lab::new();
    lab.ok(&["run", "media"]);
    let last = lab.latest();
    fs::rename(&lab.disk, lab.home.join("original")).unwrap();
    fs::create_dir(&lab.disk).unwrap();
    fs::write(lab.disk.join("unrelated"), b"keep").unwrap();
    let before = fs::read_dir(&lab.state).unwrap().count();
    assert_eq!(lab.latest(), last);
    assert_eq!(lab.json(&["history", "media", "--json"])[0]["id"], last);
    assert_eq!(fs::read_dir(&lab.state).unwrap().count(), before);
    assert!(
        !lab.command(&["run", "media"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let status = lab.status();
    assert_eq!(status["last_success"]["id"], last);
    assert_eq!(status["attempt"], "failed");
    assert_eq!(fs::read_dir(&lab.disk).unwrap().count(), 1);
    assert_eq!(fs::read(lab.disk.join("unrelated")).unwrap(), b"keep");
}

#[test]
fn s02_deny_an_unknown_archive_and_never_follow_its_control_link() {
    let lab = Lab::new();
    fs::rename(lab.disk.join("PlugBak"), lab.disk.join("saved")).unwrap();
    std::os::unix::fs::symlink(&lab.home, lab.disk.join("PlugBak")).unwrap();
    assert!(
        !lab.command(&["run", "media"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!lab.home.join("snapshots").exists());
    assert!(
        !lab.command(&["enroll", "usb"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!lab.home.join("repository.json").exists());
}

#[cfg(feature = "fault-injection")]
#[test]
fn s06_failed_drill_does_not_replace_a_good_backup_or_repeat_copy() {
    let lab = Lab::new();
    let failure = lab
        .command(&["tick", "media"])
        .env("PLUGBAK_FAULT", "drill")
        .output()
        .unwrap();
    assert!(!failure.status.success());
    let last = lab.latest();
    assert!(lab.status()["last_drill"].is_null());
    lab.ok(&["tick", "media"]);
    assert_eq!(lab.latest(), last);
    assert!(lab.status()["last_drill"].is_number());
    assert_eq!(
        fs::read_dir(lab.disk.join("PlugBak/snapshots/media"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn s04_s13_rebuild_from_disk_after_loss_of_local_index() {
    let lab = Lab::new();
    lab.ok(&["run", "media"]);
    let last = lab.latest();
    fs::rename(&lab.state, lab.home.join("old-state")).unwrap();
    assert!(lab.status()["last_success"].is_null());
    lab.ok(&["verify", "media"]);
    assert_eq!(lab.latest(), last);
    assert_eq!(lab.json(&["history", "media", "--json"])[0]["id"], last);
}

#[test]
fn s13_s15_new_rules_and_new_references_invalidate_prior_approval() {
    let lab = Lab::new();
    lab.ok(&["run", "media"]);
    let old = lab.latest();
    fs::write(lab.home.join("scratch/file"), b"changed").unwrap();
    lab.ok(&["run", "media"]);
    let plan = lab.json(&["clean", "media", "--json"]);
    let current = fs::read_to_string(&lab.config).unwrap();
    fs::write(
        &lab.config,
        current.replace("mode = \"archive\"", "mode = \"snapshot\", days = 0"),
    )
    .unwrap();
    let args = [
        "clean",
        "media",
        "--confirm",
        plan["token"].as_str().unwrap(),
    ];
    assert!(!lab.command(&args).output().unwrap().status.success());
    assert!(lab.point(&old).exists());
    fs::write(lab.home.join("docs/paper"), b"final").unwrap();
    lab.ok(&["run", "media"]);
    let plan = lab.json(&["clean", "media", "--json"]);
    lab.ok(&[
        "clean",
        "media",
        "--confirm",
        plan["token"].as_str().unwrap(),
    ]);
    let output = lab.home.join("first");
    lab.restore(&old, &output);
    assert_eq!(fs::read(output).unwrap(), b"draft");
}

#[test]
fn s11_unknown_configuration_cannot_silently_disable_protection() {
    let lab = Lab::new();
    let original = fs::read_to_string(&lab.config).unwrap();
    for invalid in [
        original.replace("archive\" }", "archve\" }"),
        original.replace("\"scratch\"", "\"docs\""),
        original.replace("\"scratch\"", "\"../outside\""),
    ] {
        fs::write(&lab.config, invalid).unwrap();
        assert!(
            !lab.command(&["run", "media"])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    assert!(!lab.disk.join("PlugBak/snapshots").exists());
}
