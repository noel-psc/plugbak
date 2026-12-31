use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::TempDir;

struct Lab {
    root: TempDir,
    config: PathBuf,
    state: PathBuf,
    now: u64,
}

impl Lab {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let config = root.path().join("jobs.toml");
        fs::write(
            &config,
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
rules = [{{ path = "private", mode = "archive" }}]
[jobs.system]
engine = "kopia"
target = "usb"
source = "/"
config = {repository:?}
sample = "private/sample"
"#,
                disk = root.path().join("disk"),
                source = root.path().join("home"),
                repository = root.path().join("private.config")
            ),
        )
        .unwrap();
        // Availability must not depend on the host's installed backup tools.
        std::os::unix::fs::symlink("/bin/false", root.path().join("rsync")).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        Self {
            root,
            config,
            state,
            now,
        }
    }

    fn record(&self, job: &str, bytes: &[u8]) -> PathBuf {
        fs::create_dir_all(&self.state).unwrap();
        let path = self.state.join(format!("{job}.test-disk.json"));
        fs::write(&path, bytes).unwrap();
        path
    }

    fn query(&self, args: &[&str], exit: i32) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_plugbak"))
            .env("PATH", self.root.path())
            .env("KOPIA_PASSWORD", "private-password")
            .arg("--config")
            .arg(&self.config)
            .arg("doctor")
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            output.status.code(),
            Some(exit),
            "{text} {:?}",
            output.stderr
        );
        assert!(output.stderr.is_empty(), "{:?}", output.stderr);
        assert!(!text.contains(['\x1b', '\r']) && !text.contains("private"));
        assert!(!text.contains(self.root.path().to_str().unwrap()));
        text
    }

    fn json(&self, job: Option<&str>, exit: i32) -> Value {
        let args = match job {
            Some(name) => vec![name, "--json"],
            None => vec!["--json"],
        };
        let data: Value = serde_json::from_str(&self.query(&args, exit)).unwrap();
        assert_eq!(data["schema"], 1);
        assert_eq!(data["ok"], exit == 0);
        data
    }
}

fn check<'a>(report: &'a Value, code: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["code"] == code)
        .unwrap_or_else(|| panic!("missing {code} in {report}"))
}

#[test]
fn s09_scoped_diagnosis_uses_host_observations_and_ignores_unrelated_jobs() {
    let lab = Lab::new();
    let success = lab.now - 3600;
    let state = json!({
        "attempt":"complete", "attempted_at":success, "since":lab.now - 20*86400,
        "last_success":{"id":"point", "created":success, "preserved":false},
        "history":[], "alert_days":0, "last_drill":lab.now - 120,
        "space_total":4096, "space_free":2048, "space_at":lab.now - 60
    })
    .to_string();
    let path = lab.record("docs", state.as_bytes());
    let broken = lab.record("system", b"private-state");
    let report = lab.json(Some("docs"), 0);
    assert_eq!(check(&report, "backup_success")["at"], success);
    assert_eq!(check(&report, "space_recorded")["at"], lab.now - 60);
    assert_eq!(check(&report, "schedule")["target"], "usb");
    assert!(!report.to_string().contains("system"));
    let all = lab.json(None, 1);
    assert_eq!(check(&all, "state_unreadable")["job"], "system");
    assert_eq!(check(&all, "executable_missing")["job"], "system");
    assert_eq!(check(&all, "backup_success")["job"], "docs");
    assert_eq!(fs::read_to_string(path).unwrap(), state);
    assert_eq!(fs::read(broken).unwrap(), b"private-state");
    assert!(!lab.root.path().join("disk").exists());
}

#[test]
fn s06_failure_and_overdue_backup_preserve_the_last_success_and_explain_next_steps() {
    let lab = Lab::new();
    let success = lab.now - 16 * 86400 - 3600;
    let state = json!({
        "since":lab.now - 40*86400, "attempt":"failed", "attempted_at":lab.now - 120,
        "last_success":{"id":"old", "created":success, "preserved":false},
        "history":[], "alert_days":14, "pending":"unfinished",
        "last_drill":lab.now - 31*86400, "space_free":12, "space_total":1024
    })
    .to_string();
    let path = lab.record("docs", state.as_bytes());
    let report = lab.json(Some("docs"), 1);
    assert_eq!(check(&report, "backup_success")["at"], success);
    assert_eq!(check(&report, "backup_overdue")["data"]["age_days"], 16);
    assert_eq!(check(&report, "backup_overdue")["level"], "error");
    assert_eq!(check(&report, "attempt_failed")["at"], lab.now - 120);
    assert_eq!(check(&report, "pending")["level"], "warning");
    assert_eq!(check(&report, "drill_due")["level"], "warning");
    assert!(check(&report, "space_low")["at"].is_null());
    let text = lab.query(&["docs"], 1);
    assert!(text.find("备份成功").unwrap() < text.find("尝试失败").unwrap());
    assert!(text.contains("journalctl -u plugbak@docs.service"));
    assert_eq!(fs::read_to_string(path).unwrap(), state);
}

#[test]
fn s09_waiting_and_absent_observations_are_distinct_from_abandoned_workers() {
    let lab = Lab::new();
    let missing = lab.json(Some("docs"), 0);
    assert_eq!(check(&missing, "state_missing")["level"], "warning");
    assert!(!lab.state.exists());
    let mut state = json!({"attempt":"waiting", "attempted_at":lab.now - 1800,
        "history":[], "alert_days":7, "since":lab.now - 8*86400 - 3600});
    lab.record("docs", state.to_string().as_bytes());
    let waiting = lab.json(Some("docs"), 0);
    assert_eq!(check(&waiting, "waiting")["level"], "info");
    assert_eq!(check(&waiting, "backup_overdue")["data"]["age_days"], 8);
    assert_eq!(check(&waiting, "backup_overdue")["level"], "warning");
    state["attempt"] = "running".into();
    lab.record("docs", state.to_string().as_bytes());
    let interrupted = lab.json(Some("docs"), 1);
    assert_eq!(check(&interrupted, "interrupted")["level"], "error");
    state["attempt"] = "complete".into();
    state["last_success"] = json!({"id":"future", "created":lab.now + 86400, "preserved":false});
    lab.record("docs", state.to_string().as_bytes());
    let future = lab.json(Some("docs"), 1);
    assert_eq!(check(&future, "clock_skew")["level"], "error");
}

#[test]
fn s11_bad_config_or_scope_returns_clean_diagnostics_without_echoing_input() {
    let lab = Lab::new();
    let unknown = lab.json(Some("private;echo"), 1);
    assert_eq!(check(&unknown, "unknown_job")["level"], "error");
    fs::write(&lab.config, b"private = 'unterminated").unwrap();
    let invalid = lab.json(None, 1);
    assert_eq!(check(&invalid, "config_invalid")["level"], "error");
    assert!(lab.query(&[], 1).contains("check-config"));
    fs::remove_file(&lab.config).unwrap();
    let missing = lab.json(None, 1);
    let hint = check(&missing, "config_invalid")["next"].as_str().unwrap();
    assert!(hint.contains("--config") && hint.contains("plugbak init"));
    assert!(!lab.state.exists());
}
