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
            .env_remove("PLUGBAK_TEST_SPACE")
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
fn s09_analyze_filesystem_works_without_config_or_mounts() {
    let temp = tempfile::tempdir().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_plugbak"))
        .arg("--config")
        .arg(temp.path().join("absent.toml"))
        .args(["analyze", "--filesystem"])
        .arg(temp.path())
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    let filesystem = &report["filesystem"];
    let capacity = filesystem["capacity_bytes"].as_u64().unwrap();
    assert!(capacity > 0 && filesystem["available_bytes"].as_u64().unwrap() <= capacity);
    assert!(report["archive"].is_null());
    assert!(fs::read_dir(temp.path()).unwrap().next().is_none());
}

#[test]
fn s09_s16_analysis_separates_logical_repetition_from_real_free_space() {
    let lab = Lab::new();
    fs::copy(lab.home.join("docs/paper"), lab.home.join("docs/duplicate")).unwrap();
    lab.ok(&["run", "media"]);
    fs::write(lab.home.join("scratch/file"), b"later").unwrap();
    lab.ok(&["run", "media"]);
    let before = lab.status();
    fs::rename(&lab.home, lab._temp.path().join("offline")).unwrap();
    let report = lab.json(&["analyze", "media", "--json"]);
    let archive = &report["archive"];
    assert_eq!(archive["restore_points"], 2);
    assert_eq!(archive["current_logical_bytes"], 15);
    assert_eq!(archive["history_logical_bytes"], 14);
    assert_eq!(archive["unique_content_bytes"], 14);
    assert_eq!(archive["repeated_logical_bytes"], 15);
    assert!(archive["directories"].is_null());
    assert!(archive["estimated_reclaimable_bytes"].is_null());
    assert!(!report.to_string().contains("paper"));
    let expanded = lab.json(&["analyze", "media", "--by-directory", "--json"]);
    assert_eq!(
        expanded["archive"]["directories"],
        serde_json::json!({"docs":20,"scratch":9})
    );
    assert_eq!(before, lab.status());
    fs::rename(&lab.disk, lab._temp.path().join("unplugged")).unwrap();
    assert!(
        !lab.command(&["analyze", "media"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!lab.disk.exists());
}

#[test]
fn s11_analysis_does_not_claim_totals_for_an_untrusted_catalog() {
    let lab = Lab::new();
    lab.ok(&["run", "media"]);
    fs::write(lab.point(&lab.latest()).join("seal"), b"bad").unwrap();
    let out = lab
        .command(&["analyze", "media", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert_eq!(
        fs::read(lab.point(&lab.latest()).join("seal")).unwrap(),
        b"bad"
    );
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

#[test]
fn s19_corrupt_neighbor_cannot_block_an_explicit_restore_or_allow_cleanup() {
    let lab = Lab::new();
    lab.ok(&["run", "media"]);
    let first = lab.latest();
    fs::write(lab.home.join("docs/paper"), b"later").unwrap();
    lab.ok(&["run", "media"]);
    let bad = lab.latest();
    fs::write(lab.point(&bad).join("seal"), b"corrupt").unwrap();
    let output = lab.home.join("saved");
    lab.restore(&first, &output);
    assert_eq!(fs::read(output).unwrap(), b"draft");
    assert!(
        !lab.command(&["clean", "media"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(lab.point(&first).exists());
}

#[cfg(feature = "fault-injection")]
#[test]
fn s19_failed_publication_is_isolated_without_erasing_evidence() {
    let lab = Lab::new();
    lab.ok(&["run", "media"]);
    let good = lab.latest();
    fs::write(lab.home.join("docs/paper"), b"later").unwrap();
    lab.interrupt(&["run", "media"], "published");
    let broken = lab.status()["pending"].as_str().unwrap().to_owned();
    fs::write(lab.point(&broken).join("manifest.json"), b"truncated").unwrap();
    let retry = lab.command(&["run", "media"]).output().unwrap();
    assert!(!retry.status.success());
    assert_eq!(lab.latest(), good);
    assert!(!lab.point(&broken).exists());
    let saved = lab.disk.join("PlugBak/quarantine/media").join(&broken);
    assert_eq!(fs::read(saved.join("manifest.json")).unwrap(), b"truncated");
    assert_eq!(fs::read(saved.join("data/docs/paper")).unwrap(), b"later");
    let output = lab.home.join("recovery");
    lab.restore(&good, &output);
    assert_eq!(fs::read(output).unwrap(), b"draft");
    lab.ok(&["run", "media"]);
    assert_ne!(lab.latest(), broken);
    assert_ne!(lab.latest(), good);
    assert!(
        !lab.command(&["clean", "media"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(saved.exists());
}

#[cfg(feature = "fault-injection")]
#[test]
fn s05_readonly_directories_can_retry_without_changing_original_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let lab = Lab::new();
    let docs = lab.home.join("docs");
    fs::set_permissions(&docs, fs::Permissions::from_mode(0o555)).unwrap();
    lab.interrupt(&["run", "media"], "sealed");
    lab.ok(&["run", "media"]);
    for path in [&docs, &lab.point(&lab.latest()).join("data/docs")] {
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o555);
        assert_eq!(fs::read(path.join("paper")).unwrap(), b"draft");
    }
}

#[cfg(feature = "fault-injection")]
#[test]
fn s05_s08_second_job_waits_for_interrupted_retirement_in_shared_repository() {
    let lab = Lab::new();
    let cfg = fs::read_to_string(&lab.config).unwrap();
    let other = cfg.split_once("[jobs.media]").unwrap().1;
    fs::write(&lab.config, format!("{cfg}\n[jobs.other]{other}")).unwrap();
    lab.ok(&["run", "media"]);
    let old = lab.latest();
    fs::write(lab.home.join("docs/paper"), b"final").unwrap();
    lab.ok(&["run", "media"]);
    let plan = lab.json(&["clean", "media", "--json"]);
    lab.interrupt(
        &[
            "clean",
            "media",
            "--confirm",
            plan["token"].as_str().unwrap(),
        ],
        "preserved",
    );
    let blocked = lab.command(&["run", "other"]).output().unwrap();
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("media"));
    assert!(
        lab.json(&["history", "other", "--json"])
            .as_array()
            .unwrap()
            .is_empty()
    );
    lab.ok(&["run", "media"]);
    lab.ok(&["run", "other"]);
    assert_eq!(
        lab.json(&["history", "other", "--json"])
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let output = lab.home.join("recovered");
    lab.restore(&old, &output);
    assert_eq!(fs::read(output).unwrap(), b"draft");
}

#[test]
#[cfg(feature = "fault-injection")]
fn s20_abandoned_transfer_allows_confirmed_cleanup_and_a_new_backup() {
    let lab = Lab::new();
    lab.ok(&["run", "media"]);
    let original = lab.latest();
    fs::write(lab.home.join("scratch/file"), b"later").unwrap();
    lab.ok(&["run", "media"]);
    lab.interrupt(&["run", "media"], "transfer");
    let plan = lab.json(&["clean", "media", "--json"]);
    let token = plan["token"].as_str().unwrap();
    assert!(lab.point(&original).exists());
    lab.ok(&["clean", "media", "--confirm", token]);
    assert!(!lab.point(&original).exists());
    lab.ok(&["run", "media"]);
    let restored = lab.home.join("protected");
    lab.restore(&original, &restored);
    assert_eq!(fs::read(restored).unwrap(), b"draft");
}

#[test]
#[cfg(feature = "fault-injection")]
fn s14_s20_budget_rejection_allows_preview_without_weakening_commit_barrier() {
    let lab = Lab::new();
    lab.ok(&["run", "media"]);
    let first = lab.latest();
    fs::write(lab.home.join("docs/big"), vec![7; 96 * 1024]).unwrap();
    let failure = lab
        .command(&["run", "media"])
        .env("PLUGBAK_TEST_SPACE", "1000000,120000")
        .output()
        .unwrap();
    assert!(!failure.status.success());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("insufficient space"));
    assert_eq!(lab.latest(), first);
    let preview = lab.json(&["clean", "media", "--json"]);
    assert!(preview["token"].is_string());
    lab.interrupt(&["run", "media"], "published");
    let inspect = lab.json(&["clean", "media", "--json"]);
    assert!(inspect["token"].is_null());
    assert!(inspect["blocked"].is_string());
    assert!(
        !lab.command(&[
            "clean",
            "media",
            "--confirm",
            preview["token"].as_str().unwrap()
        ])
        .output()
        .unwrap()
        .status
        .success()
    );
    lab.ok(&["run", "media"]);
    assert_ne!(lab.latest(), first);
}

#[test]
fn s11_corrupt_status_alerts_once_and_is_not_overwritten() {
    let lab = Lab::new();
    let record = lab.state.join("media.test-disk.json");
    fs::write(&record, b"{invalid-json").unwrap();
    for first in [true, false] {
        let result = lab.command(&["tick", "media"]).output().unwrap();
        assert!(!result.status.success());
        assert_eq!(
            String::from_utf8_lossy(&result.stderr).contains("job failed; check the journal"),
            first
        );
        assert_eq!(fs::read(&record).unwrap(), b"{invalid-json");
    }
}

#[test]
fn s11_s21_future_backup_reports_clock_failure_without_changing_success() {
    let lab = Lab::new();
    lab.ok(&["run", "media"]);
    let record = lab.state.join("media.test-disk.json");
    let mut future: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    future["last_success"]["created"] = serde_json::json!(4_102_444_800u64);
    fs::write(&record, serde_json::to_vec(&future).unwrap()).unwrap();
    let result = lab.command(&["tick", "media"]).output().unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("job failed; check the journal"));
    assert_eq!(lab.status()["last_success"], future["last_success"]);
}

#[test]
fn configuration_check_rejects_conflicts_without_accessing_offline_media() {
    let lab = Lab::new();
    fs::rename(&lab.disk, lab.home.join("detached")).unwrap();
    fs::rename(&lab.state, lab.home.join("detached-state")).unwrap();
    let report = lab.json(&["check-config", "--json"]);
    assert_eq!(report["jobs"], 1);
    let cfg = fs::read_to_string(&lab.config).unwrap();
    for invalid in [
        cfg.replace("\"scratch\"", "\"docs\""),
        cfg.replace("target = \"usb\"", "target = \"unknown\""),
    ] {
        fs::write(&lab.config, invalid).unwrap();
        assert!(
            !lab.command(&["check-config"])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    assert!(!lab.disk.exists());
    assert!(!lab.state.exists());
}

#[test]
#[cfg(feature = "fault-injection")]
fn s13_s14_s20_policy_change_after_low_space_cannot_retroactively_expire_old_data() {
    let lab = Lab::new();
    lab.ok(&["run", "media"]);
    let protected = lab.latest();
    fs::write(lab.home.join("docs/paper"), b"replaced").unwrap();
    lab.ok(&["run", "media"]);
    let original_config = fs::read_to_string(&lab.config).unwrap();
    fs::write(lab.home.join("docs/new"), vec![1; 96 * 1024]).unwrap();
    for phase in ["sealed", "transfer"] {
        let failed = lab
            .command(&["run", "media"])
            .env("PLUGBAK_TEST_SPACE", "1000000,120000")
            .output()
            .unwrap();
        assert!(!failed.status.success());
        let before = lab.json(&["clean", "media", "--json"]);
        fs::write(
            &lab.config,
            original_config.replace("mode = \"archive\"", "mode = \"snapshot\", days = 0"),
        )
        .unwrap();
        let stale = lab
            .command(&[
                "clean",
                "media",
                "--confirm",
                before["token"].as_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(!stale.status.success());
        let renewed = lab.json(&["clean", "media", "--json"]);
        lab.ok(&[
            "clean",
            "media",
            "--confirm",
            renewed["token"].as_str().unwrap(),
        ]);
        lab.interrupt(&["run", "media"], phase);
        lab.ok(&["run", "media"]);
        let latest = lab.latest();
        lab.ok(&["tick", "media"]);
        assert_eq!(latest, lab.latest());
        let dest = lab.home.join(format!("recovered-{phase}"));
        lab.restore(&protected, &dest);
        assert_eq!(fs::read(dest).unwrap(), b"draft");
        fs::write(lab.home.join("docs/new"), vec![2; 96 * 1024]).unwrap();
        fs::write(&lab.config, &original_config).unwrap();
    }
}
