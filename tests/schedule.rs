use serde_json::Value;
use std::{
    fs,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::TempDir;

struct Lab {
    root: TempDir,
    tz: String,
}

impl Lab {
    fn new(schedule: Option<&str>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let schedule = schedule
            .map(|s| format!("schedule = {s:?}"))
            .unwrap_or_default();
        fs::write(
            root.path().join("jobs.toml"),
            format!(
                r#"
state_dir = {state:?}
[targets.usb]
type = "directory"
path = {disk:?}
id = "test-disk"
[jobs.docs]
engine = "archive"
target = "usb"
source = {source:?}
rules = [{{ path = "docs", mode = "archive" }}]
{schedule}
"#,
                state = root.path().join("state"),
                disk = root.path().join("disk"),
                source = root.path().join("home"),
            ),
        )
        .unwrap();
        // Use a fixed local time zone where it is now 06:00–06:59, away from midnight.
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let tz = format!("UTC{:+}", (now / 3600 % 24) as i32 - 6);
        Self { root, tz }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_plugbak"));
        cmd.env_remove("PLUGBAK_FAULT")
            .env_remove("PLUGBAK_TEST_SPACE")
            .env_remove("KOPIA_PASSWORD")
            .env("TZ", &self.tz)
            .arg("--config")
            .arg(self.root.path().join("jobs.toml"))
            .arg("--json")
            .args(args);
        cmd
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.command(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn enroll(&self) {
        fs::create_dir(self.root.path().join("disk")).unwrap();
        fs::create_dir_all(self.root.path().join("home/docs")).unwrap();
        fs::write(self.root.path().join("home/docs/paper"), b"draft").unwrap();
        self.json(&["enroll", "usb"]);
    }
}

#[test]
fn omitted_schedule_still_backs_up_once_a_day() {
    let lab = Lab::new(None);
    lab.enroll();
    let first = lab.json(&["tick", "docs"]);
    assert_eq!(first["schedule"], "daily");
    assert!(first["last_success"]["id"].is_string());
    assert_eq!(
        lab.json(&["tick", "docs"])["last_success"],
        first["last_success"]
    );
}

#[test]
fn unknown_schedule_fails_configuration_validation() {
    let lab = Lab::new(Some("hourly"));
    let out = lab.command(&["check-config"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("hourly"));
    assert!(!lab.root.path().join("state").exists());
}

#[test]
fn manual_tick_is_read_only_even_offline_with_an_unfinished_backup() {
    let lab = Lab::new(Some("manual"));
    let state = lab.root.path().join("state");
    let status = lab.json(&["status", "docs"]);
    assert_eq!(status["schedule"], "manual");
    assert_eq!(lab.json(&["tick", "docs"]), status);
    assert!(!state.exists());

    fs::create_dir(&state).unwrap();
    let path = state.join("docs.test-disk.json");
    let interrupted =
        br#"{"attempt":"failed","pending":"unfinished","history":[],"alert_days":0,"since":1}"#;
    fs::write(&path, interrupted).unwrap();
    let status = lab.json(&["status", "docs"]);
    assert_eq!(status["pending"], "unfinished");
    assert_eq!(lab.json(&["tick", "docs"]), status);
    assert_eq!(fs::read(path).unwrap().as_slice(), interrupted);
    assert_eq!(fs::read_dir(&state).unwrap().count(), 1);
    assert!(!lab.root.path().join("disk").exists());
}

#[test]
fn manual_kopia_tick_needs_neither_repository_nor_credentials() {
    let lab = Lab::new(Some("weekly"));
    let path = lab.root.path().join("jobs.toml");
    let mut jobs = fs::read_to_string(&path).unwrap();
    jobs.push_str(&format!(
        r#"
[jobs.files]
engine = "kopia"
target = "usb"
source = {source:?}
config = {config:?}
sample = "docs/paper"
schedule = "manual"
"#,
        source = lab.root.path().join("home"),
        config = lab.root.path().join("repository.config")
    ));
    fs::write(path, jobs).unwrap();
    assert_eq!(lab.json(&["status", "docs"])["schedule"], "weekly");
    let status = lab.json(&["status", "files"]);
    assert_eq!(status["schedule"], "manual");
    assert_eq!(lab.json(&["tick", "files"]), status);
    assert!(!lab.root.path().join("state").exists());
}

#[test]
fn manual_jobs_allow_explicit_backup_and_drill_without_overdue_schedule_errors() {
    let lab = Lab::new(Some("manual"));
    lab.enroll();
    let run = lab.json(&["run", "docs"]);
    assert!(run["last_success"]["id"].is_string());
    assert_eq!(lab.json(&["tick", "docs"]), run);
    let verified = lab.json(&["verify", "docs"]);
    assert_eq!(verified["last_success"], run["last_success"]);
    assert!(verified["last_drill"].is_number());

    let path = lab.root.path().join("state/docs.test-disk.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["last_success"]["created"] = 1.into();
    state["last_drill"] = 1.into();
    fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
    let report = lab.json(&["doctor", "docs"]);
    let checks = report["checks"].as_array().unwrap();
    assert!(checks.iter().any(|item| {
        item["code"] == "manual"
            && item["next"]
                .as_str()
                .is_some_and(|s| s.contains("plugbak run docs"))
    }));
    assert!(!checks.iter().any(|item| item["code"] == "backup_overdue"));
    assert!(checks.iter().any(|item| {
        item["code"] == "drill_due"
            && item["next"]
                .as_str()
                .is_some_and(|s| s.contains("plugbak verify docs"))
    }));
}

#[test]
fn weekly_uses_calendar_days_since_the_restore_point_and_allows_forced_runs() {
    let lab = Lab::new(Some("weekly"));
    lab.enroll();
    let first = lab.json(&["tick", "docs"]);
    assert_eq!(first["schedule"], "weekly");
    let created = first["last_success"]["created"].as_u64().unwrap();
    let path = lab.root.path().join("state/docs.test-disk.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    // Six local dates ago, with a drill due independently of the backup.
    state["last_success"]["created"] = (created - 6 * 86400).into();
    state["last_drill"] = Value::Null;
    fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    let drill = lab.json(&["tick", "docs"]);
    assert_eq!(drill["last_success"], state["last_success"]);
    assert!(drill["last_drill"].is_number());

    // At 06:xx, 156 hours ago was the evening seven local dates ago.
    state["last_success"]["created"] = (created - 156 * 3600).into();
    state["last_drill"] = drill["last_drill"].clone();
    fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    let due = lab.json(&["tick", "docs"]);
    assert_ne!(due["last_success"]["id"], first["last_success"]["id"]);
    assert_eq!(
        lab.json(&["tick", "docs"])["last_success"],
        due["last_success"]
    );
    let forced = lab.json(&["run", "docs"]);
    assert_ne!(forced["last_success"]["id"], due["last_success"]["id"]);
}

#[test]
fn weekly_tick_retries_a_failed_forced_run_before_the_next_week() {
    let lab = Lab::new(Some("weekly"));
    lab.enroll();
    let first = lab.json(&["tick", "docs"]);
    let source = lab.root.path().join("home");
    let detached = lab.root.path().join("detached");
    fs::rename(&source, &detached).unwrap();
    let failed = lab.command(&["run", "docs"]).output().unwrap();
    assert!(!failed.status.success());
    let status = lab.json(&["status", "docs"]);
    assert_eq!(status["last_success"], first["last_success"]);
    assert!(status["pending"].is_string());
    fs::rename(detached, source).unwrap();
    let retry = lab.json(&["tick", "docs"]);
    assert!(retry["pending"].is_null());
    assert_eq!(retry["last_success"]["id"], status["pending"]);
}

#[test]
fn weekly_reminders_start_after_the_scheduled_day() {
    let lab = Lab::new(Some("weekly"));
    lab.enroll();
    let path = lab.root.path().join("state/docs.test-disk.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let enrolled = state["since"].as_u64().unwrap();
    for (days, warn) in [(7u64, false), (8, true)] {
        state["since"] = (enrolled - days * 86400).into();
        fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        let report = lab.json(&["doctor", "docs"]);
        let checks = report["checks"].as_array().unwrap();
        assert_eq!(
            checks.iter().any(|item| item["code"] == "backup_overdue"),
            warn
        );
    }
}
